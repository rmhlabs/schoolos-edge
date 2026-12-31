//! Facts about the machine Edge runs on.

use std::net::Ipv4Addr;

use edge_protocol::MachineInfo;

use crate::VERSION;

/// The identity this Edge reports on every sync.
pub fn machine_info() -> MachineInfo {
    MachineInfo {
        hostname: hostname::get()
            .map(|h| h.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "unknown".into()),
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        edge_version: VERSION.to_string(),
        lan_addresses: lan_ipv4().iter().map(Ipv4Addr::to_string).collect(),
    }
}

/// Non-loopback LAN IPv4 addresses of this host, most likely usable first.
pub fn lan_ipv4() -> Vec<Ipv4Addr> {
    let mut addrs: Vec<Ipv4Addr> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|iface| !iface.is_loopback())
        .filter_map(|iface| match iface.ip() {
            std::net::IpAddr::V4(ip) => Some(ip),
            _ => None,
        })
        .filter(|ip| !ip.is_link_local() && !ip.is_multicast())
        .collect();
    addrs.sort();
    addrs.dedup();
    addrs
}

/// The address terminals should push to: the first private LAN address, else
/// whatever routing picks for a LAN-looking destination.
pub fn primary_lan_ipv4() -> Option<Ipv4Addr> {
    let addrs = lan_ipv4();
    addrs.iter().copied().find(|ip| ip.is_private()).or_else(|| {
        addrs.first().copied().or_else(|| {
            std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
                .and_then(|s| {
                    s.connect((Ipv4Addr::new(192, 168, 0, 1), 80))?;
                    s.local_addr()
                })
                .ok()
                .and_then(|a| match a.ip() {
                    std::net::IpAddr::V4(ip) => Some(ip),
                    _ => None,
                })
        })
    })
}

/// The address of this host on the route to `host`: the interface the
/// terminal can reach Edge on. A PC with several adapters (Wi-Fi, a VPN, a
/// virtual switch) would otherwise hand the terminal an address it cannot
/// reach. Falls back to [`primary_lan_ipv4`].
pub fn lan_ipv4_towards(host: &str, port: u16) -> Option<Ipv4Addr> {
    use std::net::{IpAddr, ToSocketAddrs, UdpSocket};

    let target = (host, port)
        .to_socket_addrs()
        .ok()
        .and_then(|mut addrs| addrs.find(|a| a.is_ipv4()));
    target
        .and_then(|target| {
            let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
            socket.connect(target).ok()?;
            match socket.local_addr().ok()?.ip() {
                IpAddr::V4(ip) if !ip.is_unspecified() => Some(ip),
                _ => None,
            }
        })
        .or_else(primary_lan_ipv4)
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_route_to_loopback_is_loopback() {
        assert_eq!(
            super::lan_ipv4_towards("127.0.0.1", 80),
            Some(std::net::Ipv4Addr::LOCALHOST)
        );
    }
}
