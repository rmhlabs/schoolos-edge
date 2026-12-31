//! The durable event buffer. Events are written here **before** they are
//! uploaded to the cloud — at-least-once delivery across restarts and
//! multi-day outages. The cloud deduplicates by `(device, serial)` and returns
//! a cursor; rows at or below it are deleted.
//!
//! The buffer also keeps per-device read cursors and finished command results
//! (re-sent command ids return their stored result instead of re-running).

use std::path::Path;
use std::sync::Arc;

use edge_protocol::{CommandResult, CommandStatus, TerminalEvent};
use rusqlite::{Connection, params};
use serde_json::Value;
use thiserror::Error;
use tokio::sync::Mutex;

#[derive(Debug, Error)]
pub enum BufferError {
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
}

pub const UPLOAD_BATCH: usize = 500;

#[derive(Clone)]
pub struct Buffer {
    conn: Arc<Mutex<Connection>>,
}

#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct BufferStats {
    pub events: u64,
    pub oldest_buffered_at: Option<String>,
}

impl Buffer {
    pub fn open(path: &Path) -> Result<Self, BufferError> {
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS events (
                device_id   TEXT    NOT NULL,
                serial      INTEGER NOT NULL,
                event       TEXT    NOT NULL,
                buffered_at TEXT    NOT NULL,
                PRIMARY KEY (device_id, serial)
            ) WITHOUT ROWID;
            CREATE TABLE IF NOT EXISTS device_state (
                device_id   TEXT    PRIMARY KEY,
                read_cursor INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS command_results (
                command_id  TEXT    PRIMARY KEY,
                delivered   INTEGER NOT NULL DEFAULT 0,
                status      TEXT    NOT NULL,
                finished_at TEXT    NOT NULL,
                output      TEXT    NOT NULL,
                error       TEXT
            );
            ",
        )?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// A throwaway in-memory buffer (tests and diagnostics-free contexts).
    pub fn open_memory() -> Result<Self, BufferError> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS events (
                device_id   TEXT    NOT NULL,
                serial      INTEGER NOT NULL,
                event       TEXT    NOT NULL,
                buffered_at TEXT    NOT NULL,
                PRIMARY KEY (device_id, serial)
            ) WITHOUT ROWID;
            CREATE TABLE IF NOT EXISTS device_state (
                device_id   TEXT    PRIMARY KEY,
                read_cursor INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS command_results (
                command_id  TEXT    PRIMARY KEY,
                delivered   INTEGER NOT NULL DEFAULT 0,
                status      TEXT    NOT NULL,
                finished_at TEXT    NOT NULL,
                output      TEXT    NOT NULL,
                error       TEXT
            );
            ",
        )?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    // -- events -------------------------------------------------------------

    /// Buffer an event. Returns `false` when `(device, serial)` was already
    /// present (a re-pushed or re-polled duplicate).
    pub async fn insert_event(&self, device_id: &str, event: &TerminalEvent) -> Result<bool, BufferError> {
        let conn = self.conn.lock().await;
        let changed = conn.execute(
            "INSERT OR IGNORE INTO events (device_id, serial, event, buffered_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                device_id,
                event.serial as i64,
                serde_json::to_string(event)?,
                event.occurred_at
            ],
        )?;
        Ok(changed > 0)
    }

    /// Oldest first, up to `limit`.
    pub async fn pending_events(&self, device_id: &str, limit: usize) -> Result<Vec<TerminalEvent>, BufferError> {
        let conn = self.conn.lock().await;
        let mut stmt = conn.prepare("SELECT event FROM events WHERE device_id = ?1 ORDER BY serial ASC LIMIT ?2")?;
        let rows = stmt
            .query_map(params![device_id, limit as i64], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<String>, _>>()?;
        rows.iter()
            .map(|raw| serde_json::from_str(raw).map_err(BufferError::from))
            .collect()
    }

    /// Devices with at least one buffered event.
    pub async fn buffered_device_ids(&self) -> Result<Vec<String>, BufferError> {
        let conn = self.conn.lock().await;
        let mut stmt = conn.prepare("SELECT DISTINCT device_id FROM events")?;
        let ids = stmt
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<String>, _>>()?;
        Ok(ids)
    }

    /// Drop every event at or below `cursor` — the cloud has them.
    pub async fn trim_events(&self, device_id: &str, cursor: u64) -> Result<u64, BufferError> {
        let conn = self.conn.lock().await;
        let n = conn.execute(
            "DELETE FROM events WHERE device_id = ?1 AND serial <= ?2",
            params![device_id, cursor as i64],
        )?;
        Ok(n as u64)
    }

    pub async fn stats(&self) -> Result<BufferStats, BufferError> {
        let conn = self.conn.lock().await;
        let events: i64 = conn.query_row("SELECT COUNT(*) FROM events", [], |row| row.get(0))?;
        let oldest: Option<String> = conn
            .query_row("SELECT MIN(buffered_at) FROM events", [], |row| {
                row.get::<_, Option<String>>(0)
            })
            .unwrap_or(None);
        Ok(BufferStats {
            events: events.max(0) as u64,
            oldest_buffered_at: oldest,
        })
    }

    // -- read cursor ----------------------------------------------------------

    /// Highest serial already read from the terminal.
    pub async fn read_cursor(&self, device_id: &str) -> Result<u64, BufferError> {
        let conn = self.conn.lock().await;
        let cursor = conn
            .query_row(
                "SELECT read_cursor FROM device_state WHERE device_id = ?1",
                params![device_id],
                |row| row.get::<_, i64>(0),
            )
            .unwrap_or(0);
        Ok(cursor.max(0) as u64)
    }

    pub async fn set_read_cursor(&self, device_id: &str, cursor: u64) -> Result<(), BufferError> {
        let conn = self.conn.lock().await;
        conn.execute(
            "INSERT INTO device_state (device_id, read_cursor) VALUES (?1, ?2)
             ON CONFLICT(device_id) DO UPDATE SET read_cursor = MAX(read_cursor, excluded.read_cursor)",
            params![device_id, cursor as i64],
        )?;
        Ok(())
    }

    // -- command results --------------------------------------------------------

    /// Persist a finished command's result. Overwrites any earlier row with
    /// the same id and marks it not yet delivered.
    pub async fn put_result(&self, result: &CommandResult) -> Result<(), BufferError> {
        let conn = self.conn.lock().await;
        conn.execute(
            "INSERT INTO command_results (command_id, delivered, status, finished_at, output, error)
             VALUES (?1, 0, ?2, ?3, ?4, ?5)
             ON CONFLICT(command_id) DO UPDATE SET
                delivered = 0, status = excluded.status, finished_at = excluded.finished_at,
                output = excluded.output, error = excluded.error",
            params![
                result.command_id,
                status_name(result.status),
                result.finished_at,
                serde_json::to_string(&result.output)?,
                result.error
            ],
        )?;
        Ok(())
    }

    /// The stored result for a re-sent command id, if any. Marks it for
    /// (re-)delivery on the next sync without running the command again.
    pub async fn reschedule_result(&self, command_id: &str) -> Result<bool, BufferError> {
        let conn = self.conn.lock().await;
        let changed = conn.execute(
            "UPDATE command_results SET delivered = 0 WHERE command_id = ?1",
            params![command_id],
        )?;
        Ok(changed > 0)
    }

    /// Results not yet acknowledged by a successful sync.
    pub async fn pending_results(&self) -> Result<Vec<CommandResult>, BufferError> {
        let conn = self.conn.lock().await;
        let mut stmt = conn.prepare(
            "SELECT command_id, status, finished_at, output, error
             FROM command_results WHERE delivered = 0 ORDER BY finished_at ASC",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows.into_iter()
            .map(|(command_id, status, finished_at, output, error)| {
                Ok(CommandResult {
                    command_id,
                    status: parse_status(&status),
                    finished_at,
                    output: serde_json::from_str::<Value>(&output).unwrap_or(Value::Null),
                    error,
                })
            })
            .collect()
    }

    /// A sync carrying these results succeeded — mark them delivered. Rows
    /// stay so a re-sent command id still returns its stored result.
    /// Mark exactly the results a successful sync carried as delivered.
    /// Results that finished while that sync was in flight stay pending.
    pub async fn mark_results_delivered(&self, command_ids: &[String]) -> Result<(), BufferError> {
        let conn = self.conn.lock().await;
        let mut stmt = conn.prepare("UPDATE command_results SET delivered = 1 WHERE command_id = ?1")?;
        for id in command_ids {
            stmt.execute(params![id])?;
        }
        Ok(())
    }
}

fn status_name(status: CommandStatus) -> &'static str {
    match status {
        CommandStatus::Succeeded => "succeeded",
        CommandStatus::Failed => "failed",
        CommandStatus::Unsupported => "unsupported",
        CommandStatus::Expired => "expired",
    }
}

fn parse_status(name: &str) -> CommandStatus {
    match name {
        "succeeded" => CommandStatus::Succeeded,
        "unsupported" => CommandStatus::Unsupported,
        "expired" => CommandStatus::Expired,
        _ => CommandStatus::Failed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use edge_protocol::{EventKind, EventSource};

    fn event(serial: u64) -> TerminalEvent {
        TerminalEvent {
            serial,
            occurred_at: "2026-12-17T08:00:00+05:00".into(),
            device_time: None,
            kind: EventKind::AccessGranted,
            device_user_id: Some("7".into()),
            card_number: None,
            verification: None,
            attendance_status: None,
            door: None,
            major: Some(5),
            minor: Some(38),
            source: EventSource::Poll,
            raw: Value::Null,
        }
    }

    #[tokio::test]
    async fn events_survive_reopen_and_trim_by_cursor() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("b.db");
        {
            let buf = Buffer::open(&path).unwrap();
            buf.insert_event("d1", &event(10)).await.unwrap();
            buf.insert_event("d1", &event(11)).await.unwrap();
            buf.insert_event("d1", &event(11)).await.unwrap(); // dup ignored
            assert_eq!(buf.stats().await.unwrap().events, 2);
        }
        {
            let buf = Buffer::open(&path).unwrap();
            assert_eq!(buf.stats().await.unwrap().events, 2);
            let pending = buf.pending_events("d1", 500).await.unwrap();
            assert_eq!(pending.iter().map(|e| e.serial).collect::<Vec<_>>(), vec![10, 11]);
            buf.trim_events("d1", 10).await.unwrap();
            assert_eq!(buf.stats().await.unwrap().events, 1);
        }
    }

    #[tokio::test]
    async fn results_are_idempotent_and_delivery_acked() {
        let buf = Buffer::open_memory().unwrap();
        let result = CommandResult {
            command_id: "c1".into(),
            status: CommandStatus::Succeeded,
            finished_at: "2026-12-17T08:00:00Z".into(),
            output: serde_json::json!({"card_number": "123"}),
            error: None,
        };
        buf.put_result(&result).await.unwrap();
        assert_eq!(buf.pending_results().await.unwrap().len(), 1);
        // A re-sent command re-schedules its stored result.
        assert!(buf.reschedule_result("c1").await.unwrap());
        // A result that finished during the sync is not acknowledged by it.
        let later = CommandResult {
            command_id: "c2".into(),
            ..result.clone()
        };
        buf.put_result(&later).await.unwrap();
        buf.mark_results_delivered(&["c1".into()]).await.unwrap();
        let pending = buf.pending_results().await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].command_id, "c2");
        buf.mark_results_delivered(&["c2".into()]).await.unwrap();
        assert!(buf.pending_results().await.unwrap().is_empty());
        // The row stays for dedup even after delivery.
        assert!(buf.reschedule_result("c1").await.unwrap());
        assert_eq!(buf.pending_results().await.unwrap().len(), 1);
    }
}
