//! LAN discovery. Two methods, merged and deduplicated by IP:
//!
//! - **SADP**: Hikvision's discovery protocol — a UDP `Probe` to
//!   `239.255.255.250:37020` is answered by `ProbeMatch` XML from every
//!   Hikvision device on the LAN.
//! - **HTTP probe**: a sweep of the local /24 for
//!   `GET /ISAPI/System/deviceInfo` — a 401 challenge identifies an ISAPI
//!   (Hikvision-class) device even when SADP is firewalled.

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use edge_protocol::{DiscoveredTerminal, DriverKind};
use serde_json::Value;
use tokio::net::UdpSocket;
use tokio::time::timeout;
use tracing::{debug, warn};

use crate::drivers::hikvision::json as hj;
use crate::machine;
use crate::retry::rand_hex;
use crate::xmlconv::xml_to_value;

const SADP_GROUP: Ipv4Addr = Ipv4Addr::new(239, 255, 255, 250);
const SADP_PORT: u16 = 37020;
/// Per-host budget for the HTTP probe; probes run in parallel.
const PROBE_TIMEOUT: Duration = Duration::from_millis(600);

/// Scan the LAN for `timeout` and return every terminal found.
pub async fn scan(timeout_duration: Duration) -> Vec<DiscoveredTerminal> {
    let (sadp, probe) = tokio::join!(sadp_scan(timeout_duration), http_probe(timeout_duration));
    let mut found = sadp.unwrap_or_default();
    let mut seen: HashSet<String> = found.iter().map(|t| t.ip.clone()).collect();
    for terminal in probe.unwrap_or_default() {
        if seen.insert(terminal.ip.clone()) {
            found.push(terminal);
        }
    }
    found.sort_by(|a, b| a.ip.cmp(&b.ip));
    found
}

/// `UdpSocket` probe → `ProbeMatch` replies for `duration`.
async fn sadp_scan(duration: Duration) -> std::io::Result<Vec<DiscoveredTerminal>> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
    let probe = format!(
        r#"<?xml version="1.0" encoding="utf-8"?><Probe><Uuid>{}</Uuid><Types>inquiry</Types></Probe>"#,
        rand_hex(32)
    );
    socket
        .send_to(probe.as_bytes(), SocketAddr::new(IpAddr::V4(SADP_GROUP), SADP_PORT))
        .await?;

    let mut found = Vec::new();
    let deadline = tokio::time::Instant::now() + duration;
    let mut buf = vec![0u8; 8192];
    loop {
        let wait = deadline.saturating_duration_since(tokio::time::Instant::now());
        if wait.is_zero() {
            break;
        }
        match timeout(wait, socket.recv_from(&mut buf)).await {
            Ok(Ok((n, peer))) => {
                if let Some(terminal) = parse_probe_match(&buf[..n]) {
                    if found.iter().all(|t: &DiscoveredTerminal| t.ip != terminal.ip) {
                        found.push(terminal);
                    }
                } else {
                    debug!(from = %peer, "unparsed SADP datagram");
                }
            }
            Ok(Err(e)) => {
                debug!(error = %e, "SADP recv failed");
                break;
            }
            Err(_) => break, // timed out
        }
    }
    Ok(found)
}

/// One `ProbeMatch` datagram → a `DiscoveredTerminal`.
fn parse_probe_match(bytes: &[u8]) -> Option<DiscoveredTerminal> {
    let value = xml_to_value(bytes).ok()?;
    // Response is ProbeMatchList > ProbeMatch (or a bare ProbeMatch).
    let list = hj::block(&value, "ProbeMatchList");
    let matches = hj::list(hj::get(list, "ProbeMatch"));
    let m = if matches.is_empty() {
        hj::block(&value, "ProbeMatch")
    } else {
        &matches[0]
    };
    let ip = hj::s(m, &["IPv4Address", "ipv4address", "ipAddress"])?;
    Some(DiscoveredTerminal {
        vendor: "hikvision".into(),
        model: hj::s(m, &["DeviceDescription", "DeviceType", "Model"]),
        serial: hj::s(m, &["DeviceSN", "SerialNumber"]),
        firmware: hj::s(m, &["SoftwareVersion", "FirmwareVersion"]),
        mac: hj::s(m, &["MAC", "macAddress"]),
        ip,
        http_port: hj::i(m, &["HttpPort", "httpPort"]).map(|p| p as u16),
        driver: DriverKind::HikvisionIsapi,
        activated: hj::s(m, &["Activated"]).map(|a| a.eq_ignore_ascii_case("true")),
        method: "sadp".into(),
    })
}

/// Sweep the local /24 for `GET /ISAPI/System/deviceInfo`. A 401 is a
/// positive identification (ISAPI always challenges).
async fn http_probe(duration: Duration) -> std::io::Result<Vec<DiscoveredTerminal>> {
    let Some(own) = machine::primary_lan_ipv4() else {
        return Ok(vec![]);
    };
    let octets = own.octets();
    let budget = PROBE_TIMEOUT.max(duration.min(PROBE_TIMEOUT));
    let client = reqwest::Client::builder()
        .timeout(budget)
        .build()
        .map_err(|e| std::io::Error::other(e.to_string()))?;

    let mut tasks = tokio::task::JoinSet::new();
    for last in 1..=254u8 {
        if last == octets[3] {
            continue; // ourselves
        }
        let ip = Ipv4Addr::new(octets[0], octets[1], octets[2], last);
        let client = client.clone();
        tasks.spawn(async move { probe_host(&client, ip).await });
    }

    let mut found = Vec::new();
    while let Some(result) = tasks.join_next().await {
        match result {
            Ok(Some(terminal)) => found.push(terminal),
            Ok(None) => {}
            Err(e) => warn!(error = %e, "probe task failed"),
        }
    }
    Ok(found)
}

/// One host: 401 → Hikvision-class ISAPI device; 200 → also read deviceInfo.
async fn probe_host(client: &reqwest::Client, ip: Ipv4Addr) -> Option<DiscoveredTerminal> {
    let url = format!("http://{ip}/ISAPI/System/deviceInfo?format=json");
    let response = client.get(&url).send().await.ok()?;
    let status = response.status().as_u16();
    let base = DiscoveredTerminal {
        vendor: "hikvision".into(),
        model: None,
        serial: None,
        firmware: None,
        mac: None,
        ip: ip.to_string(),
        http_port: Some(80),
        driver: DriverKind::HikvisionIsapi,
        activated: None,
        method: "probe".into(),
    };
    match status {
        401 => Some(base),
        s if (200..300).contains(&s) => {
            let value: Value = response.json().await.ok()?;
            let info = hj::block(&value, "DeviceInfo");
            Some(DiscoveredTerminal {
                model: hj::s(info, &["model"]),
                serial: hj::s(info, &["serialNumber", "serialNo"]),
                firmware: hj::s(info, &["firmwareVersion", "firmware"]),
                mac: hj::s(info, &["macAddress", "MAC"]),
                activated: Some(true),
                ..base
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_probe_match() {
        let xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<ProbeMatchList><ProbeMatch><Uuid>x</Uuid><Types>inquiry</Types>
<DeviceType>DS-K1T804AMF</DeviceType><DeviceDescription>Access Control Terminal</DeviceDescription>
<DeviceSN>A1234567890</DeviceSN><MAC>aa:bb:cc:dd:ee:ff</MAC>
<IPv4Address>192.168.1.64</IPv4Address><IPv4SubnetMask>255.255.255.0</IPv4SubnetMask>
<SoftwareVersion>V1.4.21 build 250101</SoftwareVersion><Activated>true</Activated>
<HttpPort>80</HttpPort></ProbeMatch></ProbeMatchList>"#;
        let t = parse_probe_match(xml).unwrap();
        assert_eq!(t.ip, "192.168.1.64");
        assert_eq!(t.serial.as_deref(), Some("A1234567890"));
        assert_eq!(t.activated, Some(true));
        assert_eq!(t.http_port, Some(80));
        assert_eq!(t.driver, DriverKind::HikvisionIsapi);
    }
}
