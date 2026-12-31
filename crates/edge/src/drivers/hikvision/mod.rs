//! The Hikvision ISAPI driver: digest-auth HTTP, capability mapping, serial
//! and time-window event search, user/card/fingerprint CRUD, remote capture,
//! door and clock control, httpHosts push, and maintenance.

pub mod caps;
pub mod events;
pub mod json;

use std::net::Ipv4Addr;
use std::time::Duration;

use async_trait::async_trait;
use edge_protocol::{
    Card, DeviceConfig, DeviceUser, DoorAction, DriverKind, EventSource, Fingerprint, TerminalEvent, UserSpec,
};
use jiff::tz::TimeZone;
use serde_json::{Map, Value, json};
use tracing::debug;

use super::isapi_client::IsapiClient;
use super::{
    CapabilityProbe, CapturedFingerprint, DeviceCounts, DeviceFacts, DeviceTime, Driver, DriverError, PushOutcome,
};

/// Minor codes that mean "a punch" when the quirk does not say otherwise:
/// fingerprint pass (DS-K1T804AMF) plus card pass, so attendance sees both.
pub const DEFAULT_ATTENDANCE_MINORS: &[u32] = &[38];

/// Page sizes, overridable by the quirk profile.
const DEFAULT_EVENT_PAGE_SIZE: u32 = 10;
const DEFAULT_USER_PAGE_SIZE: u32 = 10;

/// DirectoryPage chunking when posting to the cloud.
pub const DIRECTORY_PAGE_USERS: usize = 100;

pub struct HikvisionIsapi {
    client: IsapiClient,
    _config: DeviceConfig,
    tz: TimeZone,
    attendance_minors: Vec<u32>,
    event_page_size: u32,
    user_page_size: u32,
    serial_search_only: bool,
    /// Remembered `AcsEvent` search shape (`events::SearchStrategy`).
    event_strategy: std::sync::atomic::AtomicU8,
}

impl HikvisionIsapi {
    pub fn new(config: &DeviceConfig) -> Self {
        let tz = TimeZone::get(&config.timezone).unwrap_or(TimeZone::UTC);
        let quirks = &config.quirks;
        Self {
            client: IsapiClient::new(config),
            _config: config.clone(),
            tz,
            attendance_minors: if quirks.attendance_minors.is_empty() {
                DEFAULT_ATTENDANCE_MINORS.to_vec()
            } else {
                quirks.attendance_minors.clone()
            },
            event_page_size: quirks.event_page_size.unwrap_or(DEFAULT_EVENT_PAGE_SIZE),
            user_page_size: quirks.user_page_size.unwrap_or(DEFAULT_USER_PAGE_SIZE),
            serial_search_only: quirks.serial_search_only,
            event_strategy: std::sync::atomic::AtomicU8::new(0),
        }
    }

    fn search(&self) -> events::EventSearch<'_> {
        events::EventSearch {
            client: &self.client,
            tz: &self.tz,
            page_size: self.event_page_size,
            attendance_minors: &self.attendance_minors,
            serial_search_only: self.serial_search_only,
            strategy: &self.event_strategy,
        }
    }

    /// Fetch every capability document that answers, `name → document`.
    async fn capability_docs(&self) -> Vec<(String, Value)> {
        let mut docs = Vec::new();
        for (name, endpoints) in caps::CAPABILITY_ENDPOINTS {
            for endpoint in *endpoints {
                match self.client.get_json(endpoint).await {
                    Ok(doc) => {
                        docs.push(((*name).to_string(), doc));
                        break;
                    }
                    Err(DriverError::Unsupported(_)) => continue,
                    Err(_) => break,
                }
            }
        }
        docs
    }

    async fn user_exists(&self, employee_no: &str) -> Result<bool, DriverError> {
        let response = self
            .client
            .post_json(
                "/ISAPI/AccessControl/UserInfo/Search",
                json!({
                    "UserInfoSearchCond": {
                        "searchID": crate::retry::rand_hex(12),
                        "searchResultPosition": 0,
                        "maxResults": 1,
                        "EmployeeNoList": [{ "employeeNo": employee_no }],
                    }
                }),
            )
            .await;
        match response {
            Ok(v) => {
                let result = json::block(&v, "UserInfoSearch");
                Ok(!json::list(json::get(result, "UserInfo")).is_empty())
            }
            Err(DriverError::Unsupported(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    async fn card_exists(&self, card_no: &str) -> Result<bool, DriverError> {
        let response = self
            .client
            .post_json(
                "/ISAPI/AccessControl/CardInfo/Search",
                json!({
                    "CardInfoSearchCond": {
                        "searchID": crate::retry::rand_hex(12),
                        "searchResultPosition": 0,
                        "maxResults": 1,
                        "CardNoList": [{ "cardNo": card_no }],
                    }
                }),
            )
            .await;
        match response {
            Ok(v) => {
                let result = json::block(&v, "CardInfoSearch");
                Ok(!json::list(json::get(result, "CardInfo")).is_empty())
            }
            Err(DriverError::Unsupported(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Interpret a ResponseStatus/`statusCode` answer.
    fn check_response_status(body: &Value, what: &str) -> Result<(), DriverError> {
        // statusCode: 1 ok; statusString "OK"/"success" variants.
        if body.is_null() {
            return Ok(());
        }
        let code = json::i(body, &["statusCode"]);
        let status = json::s(body, &["statusString", "status"]).unwrap_or_default();
        let ok = matches!(code, Some(1) | None)
            && !matches!(status.to_ascii_lowercase().as_str(), "error" | "failed" | "fail");
        if ok {
            return Ok(());
        }
        let detail = json::s(body, &["subStatusCode", "errorMsg", "statusString"]).unwrap_or_else(|| what.to_string());
        Err(DriverError::Protocol {
            status: 200,
            message: detail,
        })
    }
}

#[async_trait]
impl Driver for HikvisionIsapi {
    fn kind(&self) -> DriverKind {
        DriverKind::HikvisionIsapi
    }

    async fn device_facts(&self) -> Result<DeviceFacts, DriverError> {
        let doc = self.client.get_json("/ISAPI/System/deviceInfo").await?;
        let info = json::block(&doc, "DeviceInfo");
        Ok(DeviceFacts {
            vendor: "hikvision".into(),
            model: json::s(info, &["model"]),
            serial: json::s(info, &["serialNumber", "serialNo"]),
            firmware: json::s(info, &["firmwareVersion", "firmware"]),
            mac: json::s(info, &["macAddress", "MAC"]),
        })
    }

    async fn capabilities(&self) -> Result<CapabilityProbe, DriverError> {
        let docs = self.capability_docs().await;
        if docs.is_empty() {
            return Err(DriverError::Offline("no ISAPI capability document answered".into()));
        }
        Ok(CapabilityProbe {
            capabilities: caps::map_capabilities(&docs),
            raw: caps::raw_docs(&docs),
        })
    }

    async fn read_events(&self, after_serial: u64, limit: u32) -> Result<Vec<TerminalEvent>, DriverError> {
        events::read_events_after(&self.search(), after_serial, limit).await
    }

    async fn read_events_window(&self, from: &str, to: &str, limit: u32) -> Result<Vec<TerminalEvent>, DriverError> {
        events::read_events_window(&self.search(), from, to, limit).await
    }

    async fn read_directory(&self, include_templates: bool) -> Result<Vec<DeviceUser>, DriverError> {
        // Users, paged.
        let mut users: Vec<DeviceUser> = Vec::new();
        let search_id = crate::retry::rand_hex(16);
        let mut position = 0u32;
        loop {
            let response = self
                .client
                .post_json(
                    "/ISAPI/AccessControl/UserInfo/Search",
                    json!({
                        "UserInfoSearchCond": {
                            "searchID": search_id,
                            "searchResultPosition": position,
                            "maxResults": self.user_page_size,
                        }
                    }),
                )
                .await?;
            let result = json::block(&response, "UserInfoSearch");
            let rows = json::list(json::get(result, "UserInfo"));
            position += rows.len() as u32;
            for row in &rows {
                let id = match json::s(row, &["employeeNo", "employeeNoString"]) {
                    Some(id) if !id.is_empty() => id,
                    _ => continue,
                };
                let valid = json::block(row, "Valid");
                users.push(DeviceUser {
                    device_user_id: id,
                    name: json::s(row, &["name"]),
                    user_type: json::s(row, &["userType"]).as_deref().map(events::map_user_type),
                    valid_from: json::s(valid, &["beginTime", "startTime"]),
                    valid_until: json::s(valid, &["endTime", "stopTime"]),
                    verify_mode: json::s(row, &["userVerifyMode"]).as_deref().and_then(|m| {
                        [
                            ("card", edge_protocol::VerifyMode::Card),
                            ("fp", edge_protocol::VerifyMode::Fingerprint),
                            ("fpOrCard", edge_protocol::VerifyMode::CardOrFingerprint),
                            ("fpAndCard", edge_protocol::VerifyMode::CardAndFingerprint),
                            ("cardAndPw", edge_protocol::VerifyMode::CardAndPin),
                            ("fpAndPw", edge_protocol::VerifyMode::FingerprintAndPin),
                            ("fpAndCardAndPw", edge_protocol::VerifyMode::CardAndFingerprintAndPin),
                            ("cardOrFpOrPw", edge_protocol::VerifyMode::CardOrFingerprintOrPin),
                        ]
                        .into_iter()
                        .find(|(wire, _)| *wire == m)
                        .map(|(_, mode)| mode)
                    }),
                    cards: vec![],
                    fingerprints: vec![],
                    has_face: false,
                    has_pin: json::s(row, &["password"]).is_some(),
                });
            }
            let more = json::s(result, &["responseStatusStrg", "responseStatus"])
                .map(|s| s.eq_ignore_ascii_case("MORE"))
                .unwrap_or(false);
            if rows.is_empty() || !more {
                break;
            }
            if position >= 100_000 {
                break;
            }
        }

        // Cards, paged (page max 30 on DS-K1T804AMF).
        let search_id = crate::retry::rand_hex(16);
        let mut position = 0u32;
        loop {
            let response = self
                .client
                .post_json(
                    "/ISAPI/AccessControl/CardInfo/Search",
                    json!({
                        "CardInfoSearchCond": {
                            "searchID": search_id,
                            "searchResultPosition": position,
                            "maxResults": 30,
                        }
                    }),
                )
                .await;
            let Ok(response) = response else {
                // Card search unsupported → users without cards.
                break;
            };
            let result = json::block(&response, "CardInfoSearch");
            let rows = json::list(json::get(result, "CardInfo"));
            position += rows.len() as u32;
            for row in &rows {
                let (Some(user), Some(number)) = (
                    json::s(row, &["employeeNo", "employeeNoString"]),
                    json::s(row, &["cardNo", "cardNumber"]),
                ) else {
                    continue;
                };
                if let Some(entry) = users.iter_mut().find(|u| u.device_user_id == user) {
                    entry.cards.push(Card {
                        number,
                        card_type: json::s(row, &["cardType"])
                            .map(|t| match t.as_str() {
                                "hijackCard" => edge_protocol::CredentialType::Duress,
                                "superCard" => edge_protocol::CredentialType::Super,
                                "patrolCard" => edge_protocol::CredentialType::Patrol,
                                "dismissingCard" => edge_protocol::CredentialType::Dismissing,
                                _ => edge_protocol::CredentialType::Normal,
                            })
                            .unwrap_or_default(),
                    });
                }
            }
            let more = json::s(result, &["responseStatusStrg", "responseStatus"])
                .map(|s| s.eq_ignore_ascii_case("MORE"))
                .unwrap_or(false);
            if rows.is_empty() || !more || position >= 100_000 {
                break;
            }
        }

        // Fingerprint slots per user (FingerPrintUpload).
        for user in users.iter_mut() {
            match self
                .client
                .post_json(
                    "/ISAPI/AccessControl/FingerPrintUpload",
                    json!({
                        "FingerPrintCond": {
                            "searchID": crate::retry::rand_hex(12),
                            "employeeNo": user.device_user_id,
                            "cardReaderNo": 1,
                        }
                    }),
                )
                .await
            {
                Ok(response) => {
                    let info = json::block(&response, "FingerPrintInfo");
                    let rows = json::list(json::get(info, "FingerPrintList"));
                    for fp in rows {
                        let Some(finger) = json::i(&fp, &["fingerPrintID", "fingerprintID", "id"]) else {
                            continue;
                        };
                        user.fingerprints.push(Fingerprint {
                            finger: finger.clamp(1, 10) as u8,
                            finger_type: json::s(&fp, &["fingerType"])
                                .map(|t| match t.as_str() {
                                    "hijackFP" => edge_protocol::CredentialType::Duress,
                                    "superFP" => edge_protocol::CredentialType::Super,
                                    "patrolFP" => edge_protocol::CredentialType::Patrol,
                                    "dismissingFP" => edge_protocol::CredentialType::Dismissing,
                                    _ => edge_protocol::CredentialType::Normal,
                                })
                                .unwrap_or_default(),
                            template: if include_templates {
                                json::s(&fp, &["fingerData"])
                            } else {
                                None
                            },
                        });
                    }
                }
                Err(DriverError::Unsupported(_)) => {}
                Err(DriverError::Protocol { .. }) => {
                    // "not enrolled" comes back as a 4xx with a message.
                    debug!(user = %user.device_user_id, "no fingerprints enrolled");
                }
                Err(e) => return Err(e),
            }
        }

        Ok(users)
    }

    async fn upsert_user(&self, user: &UserSpec) -> Result<(), DriverError> {
        let mut info = Map::new();
        info.insert("employeeNo".into(), json!(user.device_user_id));
        info.insert("name".into(), json!(user.name));
        info.insert("userType".into(), json!(caps::user_type_wire(user.user_type)));
        if let Some(mode) = user.verify_mode.and_then(caps::verify_mode_wire) {
            info.insert("userVerifyMode".into(), json!(mode));
        }
        if let Some(pin) = &user.pin {
            info.insert("password".into(), json!(pin));
        }
        let mut valid = Map::new();
        valid.insert(
            "enable".into(),
            json!(user.valid_from.is_some() || user.valid_until.is_some()),
        );
        if let Some(from) = &user.valid_from {
            valid.insert("beginTime".into(), json!(from));
        }
        if let Some(until) = &user.valid_until {
            valid.insert("endTime".into(), json!(until));
        }
        valid.insert("timeType".into(), json!("local"));
        info.insert("Valid".into(), Value::Object(valid));
        // Door 1 right plan — template 1 is the default always-on plan.
        info.insert("RightPlan".into(), json!([{ "doorNo": 1, "planTemplateNo": 1 }]));
        info.insert("doorRight".into(), json!(1));

        let exists = self.user_exists(&user.device_user_id).await?;
        let body = json!({ "UserInfo": Value::Object(info) });
        if exists {
            self.client
                .put_json("/ISAPI/AccessControl/UserInfo/Modify", body)
                .await?;
        } else {
            self.client
                .post_json("/ISAPI/AccessControl/UserInfo/Record", body)
                .await?;
        }
        Ok(())
    }

    async fn delete_user(&self, device_user_id: &str) -> Result<(), DriverError> {
        self.client
            .request_delete(
                "/ISAPI/AccessControl/UserInfo/Delete",
                json!({
                    "UserInfoDelCond": {
                        "EmployeeNoList": [{ "employeeNo": device_user_id }]
                    }
                }),
            )
            .await?;
        Ok(())
    }

    async fn set_card(&self, device_user_id: &str, card: &Card) -> Result<(), DriverError> {
        let info = json!({
            "CardInfo": {
                "employeeNo": device_user_id,
                "cardNo": card.number,
                "cardType": caps::card_type_wire(card.card_type),
            }
        });
        if self.card_exists(&card.number).await? {
            self.client
                .put_json("/ISAPI/AccessControl/CardInfo/Modify", info)
                .await?;
        } else {
            self.client
                .post_json("/ISAPI/AccessControl/CardInfo/Record", info)
                .await?;
        }
        Ok(())
    }

    async fn delete_card(&self, card_number: &str) -> Result<(), DriverError> {
        self.client
            .request_delete(
                "/ISAPI/AccessControl/CardInfo/Delete",
                json!({
                    "CardInfoDelCond": {
                        "CardNoList": [{ "cardNo": card_number }]
                    }
                }),
            )
            .await?;
        Ok(())
    }

    async fn capture_card(&self, timeout: Duration) -> Result<String, DriverError> {
        let response = self
            .client
            .get_json_wait(
                "/ISAPI/AccessControl/CaptureCardInfo",
                timeout + Duration::from_secs(10),
            )
            .await?;
        let card = json::block(&response, "CardInfo");
        json::s(card, &["cardNo"])
            .filter(|n| !n.is_empty())
            .ok_or_else(|| DriverError::BadResponse("capture returned no cardNo".into()))
    }

    async fn capture_fingerprint(&self, finger: u8, timeout: Duration) -> Result<CapturedFingerprint, DriverError> {
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<CaptureFingerPrintCond version="2.0" xmlns="http://www.isapi.org/ver20/XMLSchema"><fingerNo>{finger}</fingerNo></CaptureFingerPrintCond>"#
        );
        let response = self
            .client
            .post_xml_wait(
                "/ISAPI/AccessControl/CaptureFingerPrint",
                xml,
                timeout + Duration::from_secs(10),
            )
            .await?;
        let captured = json::block(&response, "CaptureFingerPrint");
        let captured = if captured.is_null() { &response } else { captured };
        let template = json::s(captured, &["fingerData"])
            .ok_or_else(|| DriverError::BadResponse("capture returned no fingerData".into()))?;
        Ok(CapturedFingerprint {
            template,
            quality: json::i(captured, &["fingerPrintQuality", "quality"]).map(|q| q as u32),
        })
    }

    async fn set_fingerprint(&self, device_user_id: &str, fingerprint: &Fingerprint) -> Result<(), DriverError> {
        let template = fingerprint
            .template
            .clone()
            .ok_or_else(|| DriverError::BadResponse("fingerprint carries no template".into()))?;
        let body = json!({
            "FingerPrintCfg": {
                "employeeNo": device_user_id,
                "enableCardReader": 1,
                "fingerPrintID": fingerprint.finger,
                "fingerType": caps::finger_type_wire(fingerprint.finger_type),
                "fingerData": template,
            }
        });

        // Primary: FingerPrintDownload (applies to the card reader). Fallback:
        // FingerPrint/SetUp on firmware without the download endpoint.
        let response = match self
            .client
            .post_raw("/ISAPI/AccessControl/FingerPrintDownload", body.clone())
            .await
        {
            Ok(r) if r.unsupported() => {
                self.client
                    .post_json("/ISAPI/AccessControl/FingerPrint/SetUp", body)
                    .await?
            }
            Ok(r) => {
                if !(200..300).contains(&r.status) {
                    return Err(DriverError::Protocol {
                        status: r.status,
                        message: "fingerprint download rejected".into(),
                    });
                }
                r.json()?
            }
            Err(e) => return Err(e),
        };

        // FingerPrintStatus.StatusList: cardReaderRecvStatus 1 = written,
        // 5 = already enrolled (idempotent success); 0/2/3/4/7/8/10 are errors.
        let status = json::block(&response, "FingerPrintStatus");
        let status = if status.is_null() { &response } else { status };
        if let Some(s) = json::s(status, &["status"])
            && s == "success"
        {
            return Ok(());
        }
        let rows = json::list(json::get(status, "StatusList"));
        if rows.is_empty() {
            // No per-reader list → the write was accepted synchronously.
            return Self::check_response_status(&response, "fingerprint write");
        }
        for row in rows {
            let recv = json::i(&row, &["cardReaderRecvStatus"]).unwrap_or(-1);
            match recv {
                1 | 5 => {}
                other => {
                    let msg = json::s(&row, &["errorMsg"]).unwrap_or_else(|| format!("reader status {other}"));
                    return Err(DriverError::Protocol {
                        status: 200,
                        message: format!("fingerprint write failed: {msg}"),
                    });
                }
            }
        }
        Ok(())
    }

    async fn delete_fingerprints(&self, device_user_id: &str, fingers: &[u8]) -> Result<(), DriverError> {
        let body = if fingers.is_empty() {
            json!({
                "FingerPrintDelCond": {
                    "mode": "byEmployee",
                    "EmployeeNoList": [{ "employeeNo": device_user_id }]
                }
            })
        } else {
            json!({
                "FingerPrintDelCond": {
                    "mode": "byFingerPrint",
                    "FingerPrintList": [{
                        "employeeNo": device_user_id,
                        "fingerPrintID": fingers,
                    }]
                }
            })
        };
        self.client
            .put_json("/ISAPI/AccessControl/FingerPrint/Delete", body)
            .await?;
        Ok(())
    }

    async fn door(&self, door: u32, action: DoorAction) -> Result<(), DriverError> {
        let cmd = match action {
            DoorAction::Open => "open",
            DoorAction::Close => "close",
            DoorAction::AlwaysOpen => "alwaysOpen",
            DoorAction::AlwaysClosed => "alwaysClose",
        };
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<RemoteControlDoor version="2.0" xmlns="http://www.isapi.org/ver20/XMLSchema"><cmd>{cmd}</cmd></RemoteControlDoor>"#
        );
        self.client
            .put_xml(&format!("/ISAPI/AccessControl/RemoteControl/door/{door}"), xml)
            .await?;
        Ok(())
    }

    async fn get_time(&self) -> Result<DeviceTime, DriverError> {
        let doc = self.client.get_json("/ISAPI/System/time").await?;
        let time = json::block(&doc, "Time");
        let time = if time.is_null() { &doc } else { time };
        let local = json::s(time, &["localTime", "time"]);
        let (rfc3339, drift) = match &local {
            Some(raw) => {
                let (rfc, _) = events::event_time(raw, &self.tz);
                let drift = rfc
                    .parse::<jiff::Timestamp>()
                    .ok()
                    .map(|t| t.as_second() - jiff::Timestamp::now().as_second());
                (Some(rfc), drift)
            }
            None => (None, None),
        };
        Ok(DeviceTime {
            rfc3339,
            drift_seconds: drift,
            timezone_note: json::s(time, &["timeZone"]),
        })
    }

    async fn set_time(&self) -> Result<(), DriverError> {
        // Keep the terminal's own POSIX zone string (Hikvision inverts the
        // sign: CST-5 means UTC+5) — read it first, fall back to computing
        // it from the configured IANA zone.
        let zone = self
            .get_time()
            .await
            .ok()
            .and_then(|t| t.timezone_note)
            .unwrap_or_else(|| posix_zone(&self.tz));
        let local = events::now_in(&self.tz);
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Time version="2.0" xmlns="http://www.isapi.org/ver20/XMLSchema"><timeMode>manual</timeMode><localTime>{local}</localTime><timeZone>{zone}</timeZone></Time>"#
        );
        self.client.put_xml("/ISAPI/System/time", xml).await?;
        Ok(())
    }

    async fn configure_ntp(&self, server: &str) -> Result<(), DriverError> {
        let (kind, host_field) = if server.parse::<Ipv4Addr>().is_ok() {
            ("ipaddress", format!("<ipAddress>{server}</ipAddress>"))
        } else {
            ("hostname", format!("<hostName>{server}</hostName>"))
        };
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<NTPServerList version="2.0" xmlns="http://www.isapi.org/ver20/XMLSchema"><NTPServer><id>1</id><addressingFormatType>{kind}</addressingFormatType>{host_field}<portNo>123</portNo><synchronizeInterval>1440</synchronizeInterval></NTPServer></NTPServerList>"#
        );
        self.client.put_xml("/ISAPI/System/time/ntpServers", xml).await?;
        // Switch the terminal to NTP mode.
        let zone = self
            .get_time()
            .await
            .ok()
            .and_then(|t| t.timezone_note)
            .unwrap_or_else(|| posix_zone(&self.tz));
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Time version="2.0" xmlns="http://www.isapi.org/ver20/XMLSchema"><timeMode>NTP</timeMode><timeZone>{zone}</timeZone></Time>"#
        );
        self.client.put_xml("/ISAPI/System/time", xml).await?;
        Ok(())
    }

    async fn configure_push(&self, ip: Ipv4Addr, port: u16, path: &str) -> Result<(), DriverError> {
        let url = format!("http://{ip}:{port}{path}");

        // Reuse the slot already pointing at us, else a free/disabled one,
        // else slot 1.
        let mut host_id = 0u32;
        if let Ok(doc) = self.client.get_json("/ISAPI/Event/notification/httpHosts").await {
            let hosts = json::list(json::get(
                json::block(&doc, "HttpHostNotificationList"),
                "HttpHostNotification",
            ));
            let mut free: Option<u32> = None;
            for host in &hosts {
                let id = json::i(host, &["id"]).unwrap_or(0) as u32;
                let existing = json::s(host, &["url"]).unwrap_or_default();
                if existing.contains(&format!("{ip}:{port}")) || existing == url {
                    host_id = id;
                    break;
                }
                if free.is_none() && (existing.is_empty() || id == 0) {
                    free = Some(id.max(1));
                }
            }
            if host_id == 0 {
                host_id = free.unwrap_or(1);
            }
        }
        if host_id == 0 {
            host_id = 1;
        }

        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<HttpHostNotification version="2.0" xmlns="http://www.isapi.org/ver20/XMLSchema"><id>{host_id}</id><url>{url}</url><protocolType>HTTP</protocolType><parameterFormatType>JSON</parameterFormatType><addressingFormatType>ipaddress</addressingFormatType><ipAddress>{ip}</ipAddress><portNo>{port}</portNo><httpAuthenticationMethod>none</httpAuthenticationMethod></HttpHostNotification>"#
        );
        self.client
            .put_xml(&format!("/ISAPI/Event/notification/httpHosts/{host_id}"), xml)
            .await?;
        Ok(())
    }

    async fn reboot(&self) -> Result<(), DriverError> {
        let body = self
            .client
            .put_xml(
                "/ISAPI/System/reboot",
                r#"<?xml version="1.0" encoding="UTF-8"?><reboot/>"#.to_string(),
            )
            .await;
        // Some firmware returns an empty body; the PUT succeeding is enough.
        match body {
            Ok(_) => Ok(()),
            Err(DriverError::BadResponse(_)) => Ok(()),
            Err(e) => Err(e),
        }
    }

    async fn work_status(&self) -> Result<Value, DriverError> {
        let doc = self.client.get_json("/ISAPI/AccessControl/AcsWorkStatus").await?;
        Ok(json::block(&doc, "AcsWorkStatus").clone())
    }

    async fn counts(&self) -> Result<DeviceCounts, DriverError> {
        let users = self
            .client
            .get_json("/ISAPI/AccessControl/UserInfo/Count")
            .await
            .ok()
            .and_then(|v| json::i(json::block(&v, "UserInfoCount"), &["userNumber", "num"]))
            .map(|n| n as u32);
        let cards = self
            .client
            .get_json("/ISAPI/AccessControl/CardInfo/Count")
            .await
            .ok()
            .and_then(|v| json::i(json::block(&v, "CardInfoCount"), &["cardNumber", "num"]))
            .map(|n| n as u32);
        Ok(DeviceCounts {
            users,
            users_capacity: None,
            cards,
            fingerprints: None,
        })
    }

    async fn event_total(&self) -> Result<u64, DriverError> {
        events::event_total(&self.client).await
    }

    fn parse_push(&self, body: &[u8]) -> Result<PushOutcome, DriverError> {
        let value: Value =
            serde_json::from_slice(body).map_err(|e| DriverError::BadResponse(format!("push body: {e}")))?;
        let alert = json::block(&value, "EventNotificationAlert");
        let alert = if alert.is_null() { &value } else { alert };

        if json::s(alert, &["eventType"])
            .map(|t| t.eq_ignore_ascii_case("heartbeat"))
            .unwrap_or(false)
        {
            return Ok(PushOutcome {
                events: vec![],
                heartbeat: true,
            });
        }

        let event = events::normalize(alert, &self.tz, EventSource::Push, &self.attendance_minors);
        Ok(PushOutcome {
            events: event.into_iter().collect(),
            heartbeat: false,
        })
    }
}

/// POSIX-style zone string with Hikvision's inverted sign: UTC+5 → `CST-5`.
fn posix_zone(tz: &TimeZone) -> String {
    let offset = jiff::Timestamp::now().to_zoned_datetime(tz.clone()).offset().seconds();
    let hours = -offset / 3600;
    let minutes = (-offset).abs() % 3600 / 60;
    let seconds = (-offset).abs() % 60;
    format!("CST{hours}:{minutes:02}:{seconds:02}")
}
