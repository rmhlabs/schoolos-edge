//! Map ISAPI capability documents into the vendor-neutral [`Capabilities`].
//!
//! The documents are the terminal's own answers (fetched with `?format=json`),
//! kept verbatim in `raw` alongside the mapping so the cloud sees exactly what
//! Edge saw.

use edge_protocol::{
    AttendanceStatus, Capabilities, CardCaps, CredentialType, DoorAction, DoorCaps, EventCaps, FingerprintCaps,
    MaintenanceCaps, PinCaps, TimeCaps, UserCaps, UserType, VerifyMode,
};
use serde_json::{Value, json};

use super::json as j;

/// The capability resources every ISAPI access-control terminal is asked
/// about. Alternate spellings are tried in order.
pub const CAPABILITY_ENDPOINTS: &[(&str, &[&str])] = &[
    ("access_control", &["/ISAPI/AccessControl/capabilities"]),
    ("users", &["/ISAPI/AccessControl/UserInfo/capabilities"]),
    ("cards", &["/ISAPI/AccessControl/CardInfo/capabilities"]),
    (
        "fingerprints",
        &[
            "/ISAPI/AccessControl/FingerPrint/capabilities",
            "/ISAPI/AccessControl/FingerPrintCfg/capabilities",
        ],
    ),
    ("events", &["/ISAPI/AccessControl/AcsEvent/capabilities"]),
    ("notifications", &["/ISAPI/Event/notification/capabilities"]),
    (
        "notification_hosts",
        &["/ISAPI/Event/notification/httpHosts/capabilities"],
    ),
    ("time", &["/ISAPI/System/time"]),
];

/// Build the normalised model from a `name → document` map (documents may be
/// missing when the terminal answered 404).
pub fn map_capabilities(docs: &[(String, Value)]) -> Capabilities {
    let get = |name: &str| -> Option<&Value> { docs.iter().find(|(n, _)| n == name).map(|(_, v)| v) };
    let ac = get("access_control").cloned().unwrap_or(Value::Null);
    let supports = |key: &str| j::b(&ac, &[key]).unwrap_or(false);

    Capabilities {
        users: get("users").map(map_users),
        cards: get("cards").map(|doc| map_cards(doc, &ac)),
        fingerprints: get("fingerprints").map(|doc| map_fingerprints(doc, &ac)),
        faces: None,
        pin: get("users").and_then(|doc| {
            j::limit(j::path(doc, &["UserInfo", "password"]), "max").map(|max_len| PinCaps { max_len })
        }),
        verify_modes: get("users")
            .map(|doc| {
                j::options(j::path(doc, &["UserInfo", "userVerifyMode"]))
                    .iter()
                    .map(|m| map_verify_mode(m))
                    .collect()
            })
            .unwrap_or_default(),
        attendance_statuses: get("events")
            .map(|doc| {
                j::options(j::path(doc, &["AcsEvent", "InfoList", "attendanceStatus"]))
                    .iter()
                    .map(|s| map_attendance(s))
                    .collect()
            })
            .unwrap_or_default(),
        events: map_events(get("events"), get("notification_hosts")),
        doors: if supports("isSupportRemoteControlDoor") {
            Some(DoorCaps {
                doors: 1,
                actions: vec![
                    DoorAction::Open,
                    DoorAction::Close,
                    DoorAction::AlwaysOpen,
                    DoorAction::AlwaysClosed,
                ],
                schedules: supports("isSupportDoorStatusWeekPlanCfg") || supports("isSupportDoorStatusPlanTemplate"),
            })
        } else {
            None
        },
        plans: supports("isSupportUserRightPlanTemplate") || supports("isSupportVerifyPlanTemplate"),
        time: map_time(get("time")),
        maintenance: MaintenanceCaps {
            reboot: true,
            factory_reset: supports("isSupportFactoryReset"),
            work_status: supports("isSupportAcsWorkStatus"),
            firmware_upgrade: false,
        },
    }
}

fn map_users(doc: &Value) -> UserCaps {
    let user = j::block(doc, "UserInfo");
    UserCaps {
        max_users: j::i(user, &["maxRecordNum"]).unwrap_or(0) as u32,
        max_employee_no_len: j::limit(j::get(user, "employeeNo"), "max").unwrap_or(0),
        max_name_len: j::limit(j::get(user, "name"), "max").unwrap_or(0),
        validity: j::get(user, "Valid").is_some(),
        user_types: j::options(j::get(user, "userType"))
            .iter()
            .map(|t| match t.as_str() {
                "normal" => UserType::Normal,
                "visitor" => UserType::Visitor,
                "blackList" | "blockList" => UserType::Blocklist,
                _ => UserType::Other,
            })
            .collect(),
        page_size: j::limit(j::path(user, &["UserInfoSearchCond", "maxResults"]), "max").unwrap_or(10),
    }
}

fn map_cards(doc: &Value, ac: &Value) -> CardCaps {
    let card = j::block(doc, "CardInfo");
    CardCaps {
        max_cards: j::i(card, &["maxRecordNum"]).unwrap_or(0) as u32,
        max_card_no_len: j::limit(j::get(card, "cardNo"), "max").unwrap_or(0),
        card_types: j::options(j::get(card, "cardType"))
            .iter()
            .map(|t| map_card_type(t))
            .collect(),
        remote_capture: j::b(ac, &["isSupportCaptureCardInfo"]).unwrap_or(false),
    }
}

fn map_fingerprints(doc: &Value, ac: &Value) -> FingerprintCaps {
    let cfg = j::block(doc, "FingerPrintCfg");
    let cfg = if cfg.is_null() { doc } else { cfg };
    FingerprintCaps {
        max_per_user: j::limit(j::get(cfg, "fingerPrintID"), "max").unwrap_or(10),
        finger_types: j::options(j::get(cfg, "fingerType"))
            .iter()
            .map(|t| map_finger_type(t))
            .collect(),
        remote_capture: j::b(ac, &["isSupportCaptureFingerPrint"]).unwrap_or(false),
        download: true,
        upload: j::b(cfg, &["isSupportSetUp"]).unwrap_or(true),
        template_format: "hikvision.isapi".to_string(),
    }
}

fn map_events(events: Option<&Value>, hosts: Option<&Value>) -> EventCaps {
    let cond = events.map(|e| j::path(e, &["AcsEvent", "AcsEventCond"]));
    let serial = |key: &str| cond.and_then(|c| j::get(c.unwrap_or(&Value::Null), key)).is_some();
    let lan_push = hosts
        .map(|h| {
            // Host slots exist and only IPv4 addressing is needed for LAN push.
            j::i(h, &["hostNumber"]).unwrap_or(0) > 0
                && j::options(j::get(h, "addressingFormatType"))
                    .iter()
                    .any(|o| o == "ipaddress")
                && j::options(j::get(h, "parameterFormatType")).iter().any(|o| o == "JSON")
        })
        .unwrap_or(false);
    let cloud_register = hosts
        .map(|h| j::options(j::get(h, "protocolType")).iter().any(|o| o == "EHome"))
        .unwrap_or(false);
    EventCaps {
        serial_search: serial("beginSerialNo") || serial("endSerialNo"),
        time_search: serial("startTime") || serial("endTime"),
        page_size: cond
            .flatten()
            .and_then(|c| j::limit(j::get(c, "maxResults"), "max"))
            .unwrap_or(10),
        lan_push,
        stream: false,
        cloud_register,
    }
}

fn map_time(doc: Option<&Value>) -> TimeCaps {
    let doc = doc.cloned().unwrap_or(Value::Null);
    TimeCaps {
        read: !doc.is_null(),
        set: true,
        ntp: j::s(&doc, &["timeMode"]).map(|m| m == "NTP").unwrap_or(false),
    }
}

fn map_verify_mode(mode: &str) -> VerifyMode {
    match mode {
        "card" => VerifyMode::Card,
        "fp" | "finger" | "fingerprint" => VerifyMode::Fingerprint,
        "face" => VerifyMode::Face,
        "fpOrCard" | "cardOrFp" => VerifyMode::CardOrFingerprint,
        "fpAndCard" | "cardAndFp" => VerifyMode::CardAndFingerprint,
        "cardAndPw" => VerifyMode::CardAndPin,
        "fpAndPw" => VerifyMode::FingerprintAndPin,
        "fpAndCardAndPw" => VerifyMode::CardAndFingerprintAndPin,
        "cardOrFpOrPw" => VerifyMode::CardOrFingerprintOrPin,
        "faceOrCard" => VerifyMode::FaceOrCard,
        "faceOrFp" => VerifyMode::FaceOrFingerprint,
        "faceAndCard" => VerifyMode::FaceAndCard,
        _ => VerifyMode::Other,
    }
}

/// ISAPI `userVerifyMode` string for a [`VerifyMode`], used on writes.
pub fn verify_mode_wire(mode: VerifyMode) -> Option<&'static str> {
    Some(match mode {
        VerifyMode::Card => "card",
        VerifyMode::Fingerprint => "fp",
        VerifyMode::CardOrFingerprint => "fpOrCard",
        VerifyMode::CardAndFingerprint => "fpAndCard",
        VerifyMode::CardAndPin => "cardAndPw",
        VerifyMode::FingerprintAndPin => "fpAndPw",
        VerifyMode::CardAndFingerprintAndPin => "fpAndCardAndPw",
        VerifyMode::CardOrFingerprintOrPin => "cardOrFpOrPw",
        _ => return None,
    })
}

fn map_attendance(status: &str) -> AttendanceStatus {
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

fn map_card_type(value: &str) -> CredentialType {
    match value {
        "normalCard" => CredentialType::Normal,
        "hijackCard" => CredentialType::Duress,
        "superCard" => CredentialType::Super,
        "patrolCard" => CredentialType::Patrol,
        "dismissingCard" => CredentialType::Dismissing,
        _ => CredentialType::Other,
    }
}

fn map_finger_type(value: &str) -> CredentialType {
    match value {
        "normalFP" => CredentialType::Normal,
        "hijackFP" => CredentialType::Duress,
        "superFP" => CredentialType::Super,
        "patrolFP" => CredentialType::Patrol,
        "dismissingFP" => CredentialType::Dismissing,
        _ => CredentialType::Other,
    }
}

/// [`CredentialType`] → ISAPI card type string.
pub fn card_type_wire(t: CredentialType) -> &'static str {
    match t {
        CredentialType::Duress => "hijackCard",
        CredentialType::Super => "superCard",
        CredentialType::Patrol => "patrolCard",
        CredentialType::Dismissing => "dismissingCard",
        _ => "normalCard",
    }
}

/// [`CredentialType`] → ISAPI finger type string.
pub fn finger_type_wire(t: CredentialType) -> &'static str {
    match t {
        CredentialType::Duress => "hijackFP",
        CredentialType::Super => "superFP",
        CredentialType::Patrol => "patrolFP",
        CredentialType::Dismissing => "dismissingFP",
        _ => "normalFP",
    }
}

/// [`UserType`] → ISAPI userType string.
pub fn user_type_wire(t: UserType) -> &'static str {
    match t {
        UserType::Visitor => "visitor",
        UserType::Blocklist => "blackList",
        _ => "normal",
    }
}

/// Wrap raw documents into the `raw` object keyed by endpoint.
pub fn raw_docs(docs: &[(String, Value)]) -> Value {
    let mut map = serde_json::Map::new();
    for (name, doc) in docs {
        map.insert(name.clone(), doc.clone());
    }
    json!(map)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The real DS-K1T804AMF V1.4.21 capability report (fixture from
    /// production). Assert the mapping rather than the shape.
    #[test]
    fn maps_the_ds_k1t804amf_report() {
        let docs: Value =
            serde_json::from_str(include_str!("../../../tests/fixtures/hikvision_capabilities.json")).unwrap();
        let pairs: Vec<(String, Value)> = docs
            .as_object()
            .unwrap()
            .iter()
            .filter_map(|(name, section)| {
                section
                    .get("details")
                    .filter(|d| !d.is_null() && **d != json!([]))
                    .map(|details| (name.clone(), details.clone()))
            })
            .collect();

        let caps = map_capabilities(&pairs);

        let users = caps.users.unwrap();
        assert_eq!(users.max_users, 3000);
        assert_eq!(users.max_employee_no_len, 32);
        assert_eq!(users.page_size, 10);
        assert!(users.validity);

        let cards = caps.cards.unwrap();
        assert_eq!(cards.max_cards, 3000);
        assert!(cards.remote_capture);
        assert!(cards.card_types.contains(&CredentialType::Duress));

        let fp = caps.fingerprints.unwrap();
        assert_eq!(fp.max_per_user, 10);
        assert!(fp.remote_capture && fp.upload && fp.download);

        assert!(caps.events.serial_search);
        assert!(caps.events.time_search);
        assert_eq!(caps.events.page_size, 10);
        assert!(caps.events.lan_push);
        assert!(caps.events.cloud_register); // EHome is offered
        assert!(!caps.events.stream);

        let doors = caps.doors.unwrap();
        assert_eq!(doors.doors, 1);
        assert!(doors.schedules);
        assert!(caps.plans);
        assert!(caps.time.ntp);
        assert!(caps.maintenance.reboot && caps.maintenance.work_status);

        assert!(caps.verify_modes.contains(&VerifyMode::CardAndFingerprintAndPin));
        assert!(caps.attendance_statuses.contains(&AttendanceStatus::OvertimeIn));
        assert_eq!(caps.pin.unwrap().max_len, 8);
    }
}
