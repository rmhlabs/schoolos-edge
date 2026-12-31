//! A fake SchoolOS on the loopback interface, for trying Edge and its Windows
//! setup end to end. It accepts every pairing code but `WRONG`, hands out one
//! terminal, and prints what arrives.
//!
//! ```sh
//! cargo run -p schoolos-edge --example mock_terminal -- 127.0.0.1:18080
//! cargo run -p schoolos-edge --example mock_cloud -- 127.0.0.1:18090 127.0.0.1:18080
//! schoolos-edge pair ABCD2345 --cloud http://127.0.0.1:18090
//! ```

#[path = "../tests/support/mod.rs"]
mod support;

use std::net::SocketAddr;
use std::time::Duration;

#[tokio::main]
async fn main() {
    let mut args = std::env::args().skip(1);
    let bind = args.next().unwrap_or_else(|| "127.0.0.1:18090".into());
    let terminal: SocketAddr = args
        .next()
        .unwrap_or_else(|| "127.0.0.1:18080".into())
        .parse()
        .expect("the terminal's address");

    let cloud = support::MockCloud::start_on(&bind).await;
    cloud.state.lock().unwrap().config = Some(edge_protocol::EdgeConfig {
        version: 1,
        edge_id: "edge_01".into(),
        name: "Test edge".into(),
        channel: "stable".into(),
        listen_port: 7380,
        catch_up_seconds: 5,
        status_seconds: 60,
        max_clock_drift_seconds: 120,
        devices: vec![support::device_config("gate", terminal)],
    });
    println!("mock cloud on {}", cloud.base);

    let mut seen = (0, 0, 0);
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let state = cloud.state.lock().unwrap();
        let events: usize = state.event_batches.iter().map(|batch| batch.events.len()).sum();
        let now = (state.pair_calls, state.sync_requests.len(), events);
        if now.0 != seen.0 || now.2 != seen.2 {
            println!("{} pairings, {} syncs, {} events", now.0, now.1, now.2);
        }
        seen = now;
    }
}
