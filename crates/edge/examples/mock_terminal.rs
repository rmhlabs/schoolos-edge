//! A fake Hikvision DS-K1T804AMF on the loopback interface, for trying Edge
//! end to end without hardware. It speaks digest-auth ISAPI, serves the real
//! terminal's capability documents, and produces a fingerprint punch every
//! few seconds.
//!
//! ```sh
//! cargo run -p schoolos-edge --example mock_terminal -- 127.0.0.1:18080
//! ```
//!
//! Point a device at it with driver `hikvision_isapi`, username `admin` and
//! password `edge-pass-123`.

#[path = "../tests/support/mod.rs"]
mod support;

use std::time::Duration;

#[tokio::main]
async fn main() {
    let bind = std::env::args().nth(1).unwrap_or_else(|| "127.0.0.1:18080".into());
    let terminal = support::MockIsapi::start_on(&bind).await;
    println!("mock terminal on {} (admin / {})", terminal.addr, support::PASSWORD);

    let mut serial = 0;
    loop {
        serial += 1;
        terminal.add_event(serial, &format!("{}", 1000 + serial % 5));
        println!("event {serial}");
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}
