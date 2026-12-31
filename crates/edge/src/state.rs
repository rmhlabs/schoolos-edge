//! The Edge state directory: pairing token, identity, last config, the SQLite
//! buffer and rolling logs.
//!
//! - Windows: `%ProgramData%\SchoolOS Edge`
//! - Linux: `/var/lib/schoolos-edge`
//! - macOS (dev): `~/Library/Application Support/SchoolOS Edge`
//! - override: `SCHOOLOS_EDGE_HOME`

use std::fs;
use std::path::{Path, PathBuf};

use edge_protocol::EdgeConfig;
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum StateError {
    #[error("cannot determine a state directory")]
    NoHome,
    #[error("state dir io: {0}")]
    Io(#[from] std::io::Error),
    #[error("state dir json: {0}")]
    Json(#[from] serde_json::Error),
}

/// Persisted after pairing: who this Edge is and where it calls home.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Identity {
    pub edge_id: String,
    pub cloud_base: String,
    pub tenant_name: String,
    pub campus_name: String,
}

/// Marker written just before a binary swap; cleared by the first successful
/// sync inside [`crate::UPDATE_VERIFY_WINDOW`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PendingUpdate {
    /// The version now running.
    pub version: String,
    /// The version `previous` holds, restored if verification fails.
    pub rolled_back_from: String,
    /// Backup of the previous binary.
    pub previous_path: PathBuf,
    pub started_at_unix: i64,
}

/// Written after a rollback so the next successful sync can report it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RollbackReport {
    pub rolled_back_from: String,
}

#[derive(Clone, Debug)]
pub struct StateDir {
    root: PathBuf,
}

impl StateDir {
    /// Resolve (and create) the platform state directory.
    pub fn open() -> Result<Self, StateError> {
        Self::open_at(default_dir()?)
    }

    pub fn open_at(root: PathBuf) -> Result<Self, StateError> {
        fs::create_dir_all(&root)?;
        fs::create_dir_all(root.join("logs"))?;
        fs::create_dir_all(root.join("updates"))?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.root.join("logs")
    }

    pub fn updates_dir(&self) -> PathBuf {
        self.root.join("updates")
    }

    fn token_path(&self) -> PathBuf {
        self.root.join("token")
    }

    fn identity_path(&self) -> PathBuf {
        self.root.join("identity.json")
    }

    fn config_path(&self) -> PathBuf {
        self.root.join("config.json")
    }

    pub fn buffer_path(&self) -> PathBuf {
        self.root.join("buffer.db")
    }

    /// Stored capability report per device, so a firmware change re-posts.
    pub fn caps_path(&self, device_id: &str) -> PathBuf {
        self.root.join(format!("caps-{device_id}.json"))
    }

    fn pending_update_path(&self) -> PathBuf {
        self.root.join("pending-update.json")
    }

    fn rollback_report_path(&self) -> PathBuf {
        self.root.join("rollback-report.json")
    }

    // -- token --------------------------------------------------------------

    pub fn write_token(&self, token: &str) -> Result<(), StateError> {
        fs::write(self.token_path(), token)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(self.token_path(), fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    }

    pub fn token(&self) -> Result<Option<String>, StateError> {
        match fs::read_to_string(self.token_path()) {
            Ok(t) => Ok(Some(t.trim().to_string())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Forget what belonged to the previous pairing: its devices, and the
    /// punches waiting for them. The terminals still have those, and the new
    /// pairing reads them again.
    pub fn forget_devices(&self) -> Result<(), StateError> {
        remove_if_exists(&self.config_path())?;
        for name in ["buffer.db", "buffer.db-wal", "buffer.db-shm"] {
            remove_if_exists(&self.root.join(name))?;
        }
        for entry in fs::read_dir(&self.root)? {
            let path = entry?.path();
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            if name.starts_with("caps-") && name.ends_with(".json") {
                remove_if_exists(&path)?;
            }
        }
        Ok(())
    }

    // -- identity / config --------------------------------------------------

    pub fn write_identity(&self, identity: &Identity) -> Result<(), StateError> {
        fs::write(self.identity_path(), serde_json::to_vec_pretty(identity)?)?;
        Ok(())
    }

    pub fn identity(&self) -> Result<Option<Identity>, StateError> {
        read_json(&self.identity_path())
    }

    pub fn write_config(&self, config: &EdgeConfig) -> Result<(), StateError> {
        fs::write(self.config_path(), serde_json::to_vec_pretty(config)?)?;
        Ok(())
    }

    pub fn config(&self) -> Result<Option<EdgeConfig>, StateError> {
        read_json(&self.config_path())
    }

    // -- update markers -------------------------------------------------------

    pub fn write_pending_update(&self, pending: &PendingUpdate) -> Result<(), StateError> {
        fs::write(self.pending_update_path(), serde_json::to_vec_pretty(pending)?)?;
        Ok(())
    }

    pub fn pending_update(&self) -> Result<Option<PendingUpdate>, StateError> {
        read_json(&self.pending_update_path())
    }

    pub fn clear_pending_update(&self) -> Result<(), StateError> {
        remove_if_exists(&self.pending_update_path())
    }

    pub fn write_rollback_report(&self, report: &RollbackReport) -> Result<(), StateError> {
        fs::write(self.rollback_report_path(), serde_json::to_vec_pretty(report)?)?;
        Ok(())
    }

    /// Read and clear the rollback report — it is reported exactly once.
    pub fn take_rollback_report(&self) -> Result<Option<RollbackReport>, StateError> {
        let report: Option<RollbackReport> = read_json(&self.rollback_report_path())?;
        if report.is_some() {
            remove_if_exists(&self.rollback_report_path())?;
        }
        Ok(report)
    }

    /// Read a json blob if present.
    pub fn read_json<T: serde::de::DeserializeOwned>(&self, path: &Path) -> Result<Option<T>, StateError> {
        read_json(path)
    }

    pub fn write_json<T: Serialize>(&self, path: &Path, value: &T) -> Result<(), StateError> {
        fs::write(path, serde_json::to_vec_pretty(value)?)?;
        Ok(())
    }
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>, StateError> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn remove_if_exists(path: &Path) -> Result<(), StateError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// The platform default state directory.
pub fn default_dir() -> Result<PathBuf, StateError> {
    if let Ok(dir) = std::env::var("SCHOOLOS_EDGE_HOME")
        && !dir.is_empty()
    {
        return Ok(PathBuf::from(dir));
    }

    #[cfg(windows)]
    {
        let base = std::env::var("ProgramData").unwrap_or_else(|_| r"C:\ProgramData".into());
        return Ok(PathBuf::from(base).join("SchoolOS Edge"));
    }

    #[cfg(target_os = "macos")]
    {
        let home = std::env::var("HOME").map_err(|_| StateError::NoHome)?;
        return Ok(PathBuf::from(home)
            .join("Library")
            .join("Application Support")
            .join("SchoolOS Edge"));
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        return Ok(PathBuf::from("/var/lib/schoolos-edge"));
    }

    #[allow(unreachable_code)]
    Err(StateError::NoHome)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn another_pairing_forgets_the_terminals_of_the_one_before() {
        let dir = tempfile::tempdir().unwrap();
        let state = StateDir::open_at(dir.path().to_path_buf()).unwrap();
        fs::write(state.config_path(), "{}").unwrap();
        fs::write(state.caps_path("gate"), "{}").unwrap();
        let buffer = crate::buffer::Buffer::open(&state.buffer_path()).unwrap();
        buffer.set_read_cursor("gate", 42).await.unwrap();
        drop(buffer);
        state.write_token("soe_1").unwrap();

        state.forget_devices().unwrap();

        assert!(state.config().unwrap().is_none());
        assert!(!state.caps_path("gate").exists());
        let buffer = crate::buffer::Buffer::open(&state.buffer_path()).unwrap();
        assert_eq!(buffer.read_cursor("gate").await.unwrap(), 0);
        assert_eq!(state.token().unwrap().as_deref(), Some("soe_1"));
    }
}
