//! The Hikvision driver against the mock ISAPI terminal (digest auth,
//! capability docs from the production fixture, serial-paged events).

mod support;

use std::sync::Arc;

use edge_protocol::{DoorAction, UserSpec};
use schoolos_edge::drivers::{DriverError, build};
use support::MockIsapi;

fn driver(isapi: &MockIsapi) -> Arc<dyn schoolos_edge::drivers::Driver> {
    build(&isapi.device_config("dev-1"))
}

#[tokio::test]
async fn device_facts_come_back_over_digest_auth() {
    let isapi = MockIsapi::start().await;
    let facts = driver(&isapi).device_facts().await.unwrap();
    assert_eq!(facts.model.as_deref(), Some("DS-K1T804AMF"));
    assert_eq!(facts.serial.as_deref(), Some("A1234567890"));
    assert_eq!(facts.firmware.as_deref(), Some("V1.4.21 build 250101"));
}

#[tokio::test]
async fn wrong_password_is_an_auth_error() {
    let isapi = MockIsapi::start().await;
    let mut config = isapi.device_config("dev-1");
    config.password = Some("wrong".into());
    let err = build(&config).device_facts().await.unwrap_err();
    assert!(matches!(err, DriverError::Auth));
}

#[tokio::test]
async fn capabilities_map_the_fixture_documents() {
    let isapi = MockIsapi::start().await;
    let probe = driver(&isapi).capabilities().await.unwrap();
    let caps = &probe.capabilities;
    assert_eq!(caps.users.as_ref().map(|u| u.max_users), Some(3000));
    assert_eq!(caps.cards.as_ref().map(|c| c.remote_capture), Some(true));
    assert!(caps.events.serial_search);
    assert!(probe.raw.is_object());
}

#[tokio::test]
async fn events_page_by_serial_and_stop_at_the_end() {
    let isapi = MockIsapi::start().await;
    for serial in 1..=25u64 {
        isapi.add_event(serial, "7");
    }
    let driver = driver(&isapi);

    // Page size is 10: 25 events need three pages.
    let all = driver.read_events(0, 500).await.unwrap();
    assert_eq!(all.len(), 25);
    assert_eq!(all.first().unwrap().serial, 1);
    assert_eq!(all.last().unwrap().serial, 25);

    let after = driver.read_events(20, 500).await.unwrap();
    assert_eq!(after.len(), 5);
    assert_eq!(after[0].serial, 21);

    assert_eq!(driver.event_total().await.unwrap(), 25);
}

#[tokio::test]
async fn user_card_fingerprint_and_door_commands_land() {
    let isapi = MockIsapi::start().await;
    let driver = driver(&isapi);

    driver
        .upsert_user(&UserSpec {
            device_user_id: "7".into(),
            name: "Aisha".into(),
            user_type: edge_protocol::UserType::Normal,
            valid_from: None,
            valid_until: None,
            verify_mode: None,
            pin: None,
        })
        .await
        .unwrap();
    {
        let st = isapi.state.lock().unwrap();
        assert_eq!(st.written_users.len(), 1);
        assert_eq!(st.users.len(), 1);
    }

    driver
        .set_card(
            "7",
            &edge_protocol::Card {
                number: "112233".into(),
                card_type: edge_protocol::CredentialType::Normal,
            },
        )
        .await
        .unwrap();
    driver
        .set_fingerprint(
            "7",
            &edge_protocol::Fingerprint {
                finger: 1,
                finger_type: edge_protocol::CredentialType::Normal,
                template: Some("VGVzdA==".into()),
            },
        )
        .await
        .unwrap();
    driver.door(1, DoorAction::Open).await.unwrap();

    let st = isapi.state.lock().unwrap();
    assert_eq!(st.written_cards.len(), 1);
    assert_eq!(st.written_fingerprints.len(), 1);
    assert_eq!(st.door_cmds, vec!["open".to_string()]);
}

#[tokio::test]
async fn captures_and_time_work() {
    let isapi = MockIsapi::start().await;
    let driver = driver(&isapi);

    let card = driver.capture_card(std::time::Duration::from_secs(5)).await.unwrap();
    assert_eq!(card, "99887766");

    let finger = driver
        .capture_fingerprint(1, std::time::Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(finger.template, "VGVzdFRlbXBsYXRl");
    assert_eq!(finger.quality, Some(87));

    let time = driver.get_time().await.unwrap();
    assert_eq!(time.timezone_note.as_deref(), Some("CST-5:00:00"));
}

#[tokio::test]
async fn falls_back_to_newest_first_minor_search_when_serial_search_is_rejected() {
    let terminal = MockIsapi::start().await;
    terminal.state.lock().unwrap().reverse_minor_only = true;
    for serial in 1..=25 {
        terminal.add_event(serial, "1001");
    }
    let driver = driver(&terminal);

    let events = driver.read_events(12, 100).await.unwrap();
    let serials: Vec<u64> = events.iter().map(|e| e.serial).collect();
    assert_eq!(serials, (13..=25).collect::<Vec<_>>());

    // The working shape is remembered: no more rejected probes.
    let searches = |t: &MockIsapi| {
        t.state
            .lock()
            .unwrap()
            .log
            .iter()
            .filter(|l| l.contains("AcsEvent"))
            .count()
    };
    let before = searches(&terminal);
    terminal.add_event(26, "1001");
    let events = driver.read_events(25, 100).await.unwrap();
    assert_eq!(events.iter().map(|e| e.serial).collect::<Vec<_>>(), vec![26]);
    let calls = searches(&terminal) - before;
    assert_eq!(calls, 1, "expected only the remembered strategy, saw {calls} searches");
}
