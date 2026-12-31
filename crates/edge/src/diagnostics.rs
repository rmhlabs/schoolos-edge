//! `CollectDiagnostics`: the recent log tail, the applied config with
//! secrets redacted, buffer stats and per-device health — everything the
//! portal needs to see what Edge sees, without exposing credentials.

use std::sync::Arc;

use serde_json::{Value, json};

use crate::VERSION;
use crate::runtime::Shared;

/// Log lines included in one diagnostics bundle.
const LOG_TAIL_LINES: usize = 200;

pub async fn collect(shared: &Arc<Shared>) -> Value {
    json!({
        "edge_version": VERSION,
        "machine": shared.machine,
        "config": redacted_config(shared).await,
        "buffer": shared.buffer.stats().await.unwrap_or_default(),
        "devices": shared.statuses.read().await.values().cloned().collect::<Vec<_>>(),
        "log_tail": log_tail(shared),
    })
}

/// The applied config with passwords and credentials replaced by `•••`.
async fn redacted_config(shared: &Arc<Shared>) -> Value {
    let config = shared.config.read().await.clone();
    match config {
        None => Value::Null,
        Some(mut config) => {
            for device in &mut config.devices {
                if device.password.is_some() {
                    device.password = Some("•••".into());
                }
            }
            serde_json::to_value(config).unwrap_or(Value::Null)
        }
    }
}

/// The tail of the most recent log file in the state dir.
fn log_tail(shared: &Arc<Shared>) -> Vec<String> {
    let logs = shared.state.logs_dir();
    let mut files: Vec<_> = std::fs::read_dir(&logs)
        .map(|rd| rd.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    files.sort();
    let Some(newest) = files.last() else {
        return vec![];
    };
    let Ok(content) = std::fs::read_to_string(newest) else {
        return vec![];
    };
    let lines: Vec<&str> = content.lines().collect();
    let skip = lines.len().saturating_sub(LOG_TAIL_LINES);
    lines.into_iter().skip(skip).map(str::to_string).collect()
}
