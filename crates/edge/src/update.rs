//! Self-update. `GET /update` offers a release; the binary is downloaded,
//! its SHA-256 checked against the offer and the Ed25519 signature over that
//! digest verified against the release public key compiled in from
//! `release.pub`. The swap keeps the previous binary for rollback: a
//! `pending-update` marker must be cleared by a successful sync within
//! [`crate::UPDATE_VERIFY_WINDOW`], or `previous` is restored and the
//! rollback reported.

use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use edge_protocol::UpdateOffer;
use serde_json::{Value, json};
use sha2::Digest;
use thiserror::Error;
use tracing::{error, info, warn};

use crate::VERSION;
use crate::runtime::Shared;
use crate::state::PendingUpdate;

/// The release public key, compiled in. `release.pub` holds it as hex
/// (or base64); the private half stays outside the repo.
const RELEASE_PUB: &str = include_str!("../release.pub");

/// Re-check the release offer every six hours.
const CHECK_EVERY: Duration = Duration::from_secs(6 * 3600);

#[derive(Debug, Error)]
pub enum UpdateError {
    #[error("cloud: {0}")]
    Cloud(#[from] crate::cloud::CloudError),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("state: {0}")]
    State(#[from] crate::state::StateError),
    #[error("release public key is invalid")]
    BadKey,
    #[error("bad sha256 in offer: {0}")]
    BadSha(String),
    #[error("bad signature encoding: {0}")]
    BadSignature(String),
    #[error("download sha256 does not match the offer")]
    HashMismatch,
    #[error("signature verification failed")]
    SignatureMismatch,
    #[error("self-replace failed: {0}")]
    Replace(String),
}

/// `<os>-<arch>` the update feed keys offers by.
pub fn target() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

/// The compiled-in release key.
pub fn release_key() -> Result<VerifyingKey, UpdateError> {
    let raw = RELEASE_PUB.trim();
    let bytes = if raw.len() == 64 && raw.chars().all(|c| c.is_ascii_hexdigit()) {
        hex::decode(raw).map_err(|_| UpdateError::BadKey)?
    } else {
        base64::engine::general_purpose::STANDARD
            .decode(raw)
            .map_err(|_| UpdateError::BadKey)?
    };
    let key: [u8; 32] = bytes.try_into().map_err(|_| UpdateError::BadKey)?;
    VerifyingKey::from_bytes(&key).map_err(|_| UpdateError::BadKey)
}

/// SHA-256 of `bytes`, lowercase hex.
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(sha2::Sha256::digest(bytes))
}

/// Verify `signature_b64` (Ed25519 over the raw SHA-256 digest bytes) against
/// `pubkey` — pure so tests can use their own keypair.
pub fn verify_signature(digest_hex: &str, signature_b64: &str, pubkey: &VerifyingKey) -> Result<(), UpdateError> {
    let digest = hex::decode(digest_hex.trim()).map_err(|e| UpdateError::BadSha(e.to_string()))?;
    let sig_bytes = base64::engine::general_purpose::STANDARD
        .decode(signature_b64.trim())
        .map_err(|e| UpdateError::BadSignature(e.to_string()))?;
    let signature = Signature::from_slice(&sig_bytes).map_err(|e| UpdateError::BadSignature(e.to_string()))?;
    pubkey
        .verify(&digest, &signature)
        .map_err(|_| UpdateError::SignatureMismatch)
}

/// Check the offer and verify a downloaded artifact against it. Returns the
/// verified bytes; callers then decide to swap.
pub async fn verified_download(shared: &Shared, offer: &UpdateOffer) -> Result<bytes::Bytes, UpdateError> {
    let bytes = shared.cloud.download(&offer.url).await?;
    let digest = sha256_hex(&bytes);
    if !digest.eq_ignore_ascii_case(offer.sha256.trim()) {
        return Err(UpdateError::HashMismatch);
    }
    verify_signature(&offer.sha256, &offer.signature, &release_key()?)?;
    Ok(bytes)
}

/// One update check: fetch the offer, download and verify, swap and exit so
/// the service manager starts the new binary. Returns what happened (for the
/// `CheckUpdate` command's result output); an applied update never returns.
pub async fn check_once(shared: &Arc<Shared>) -> Result<Value, UpdateError> {
    let channel = shared
        .config
        .read()
        .await
        .as_ref()
        .map(|c| c.channel.clone())
        .unwrap_or_else(|| "stable".into());
    let Some(offer) = shared.cloud.check_update(&target(), VERSION, &channel).await? else {
        return Ok(json!({ "update": false, "current": VERSION }));
    };
    if offer.version == VERSION {
        return Ok(json!({ "update": false, "current": VERSION }));
    }
    info!(version = %offer.version, "update offered; downloading");
    let bytes = verified_download(shared, &offer).await?;
    apply(shared, &offer, &bytes).await?; // exits the process on success
    Ok(json!({ "update": true, "version": offer.version }))
}

/// Periodic checker (six hours).
pub async fn periodic(shared: Arc<Shared>) {
    let mut tick = tokio::time::interval(CHECK_EVERY);
    tick.tick().await; // the first tick is immediate
    loop {
        tick.tick().await;
        match check_once(&shared).await {
            Ok(_) => {}
            Err(e) => warn!(error = %e, "update check failed"),
        }
    }
}

/// Write the new binary, mark pending verification, swap and exit.
async fn apply(shared: &Arc<Shared>, offer: &UpdateOffer, bytes: &[u8]) -> Result<(), UpdateError> {
    let dir = shared.state.updates_dir();
    let new_path = dir.join(format!("schoolos-edge-{}", offer.version));
    let previous_path = dir.join("previous");
    std::fs::write(&new_path, bytes)?;

    let exe = std::env::current_exe()?;
    std::fs::copy(&exe, &previous_path)?;

    shared.state.write_pending_update(&PendingUpdate {
        version: offer.version.clone(),
        rolled_back_from: VERSION.to_string(),
        previous_path: previous_path.clone(),
        started_at_unix: unix_now(),
    })?;

    info!(version = %offer.version, "swapping binary and restarting");
    self_replace::self_replace(&new_path).map_err(|e| UpdateError::Replace(e.to_string()))?;
    std::process::exit(0);
}

/// If a `pending-update` marker exists, the new binary must prove itself with
/// a successful sync inside the verification window — else restore
/// `previous`, record the rollback and exit for the service manager.
pub async fn spawn_watchdog(shared: &Arc<Shared>) {
    let Ok(Some(pending)) = shared.state.pending_update() else {
        return;
    };
    info!(
        version = %pending.version,
        from = %pending.rolled_back_from,
        "update pending verification"
    );
    let elapsed = unix_now() - pending.started_at_unix;
    let remaining = (crate::UPDATE_VERIFY_WINDOW.as_secs() as i64) - elapsed;
    if remaining <= 0 {
        // Already past the window without a sync: roll back now.
        rollback(shared, &pending);
        return;
    }
    let shared = shared.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(remaining as u64)).await;
        if shared.successful_syncs.load(std::sync::atomic::Ordering::Relaxed) > 0 {
            return; // verified by the normal sync path clearing the marker
        }
        warn!(
            version = %pending.version,
            "no sync inside the verification window; rolling back"
        );
        rollback(&shared, &pending);
    });
}

/// Restore `previous` over the current exe, record the rollback, exit.
fn rollback(shared: &Arc<Shared>, pending: &PendingUpdate) {
    if let Err(e) = shared.state.write_rollback_report(&crate::state::RollbackReport {
        rolled_back_from: pending.version.clone(),
    }) {
        error!(error = %e, "rollback report write failed");
    }
    match self_replace::self_replace(&pending.previous_path) {
        Ok(()) => {}
        Err(e) => {
            error!(error = %e, "rollback self-replace failed");
        }
    }
    std::process::exit(0);
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    fn test_keypair() -> (SigningKey, VerifyingKey) {
        let signing = SigningKey::from_bytes(&[7u8; 32]);
        (signing.clone(), signing.verifying_key())
    }

    #[test]
    fn verifies_a_good_signature() {
        let (signing, verify) = test_keypair();
        let digest = sha256_hex(b"the release bytes");
        let raw = hex::decode(&digest).unwrap();
        let signature = base64::engine::general_purpose::STANDARD.encode(signing.sign(&raw).to_bytes());
        assert!(verify_signature(&digest, &signature, &verify).is_ok());
    }

    #[test]
    fn rejects_bad_signatures_and_digests() {
        let (signing, verify) = test_keypair();
        let other = sha256_hex(b"different bytes");
        let raw = hex::decode(&other).unwrap();
        let signature = base64::engine::general_purpose::STANDARD.encode(signing.sign(&raw).to_bytes());
        // Signed a different digest.
        let digest = sha256_hex(b"the release bytes");
        assert!(matches!(
            verify_signature(&digest, &signature, &verify),
            Err(UpdateError::SignatureMismatch)
        ));
        // Garbage signature.
        assert!(verify_signature(&digest, "!!!", &verify).is_err());
    }

    #[test]
    fn release_key_parses() {
        release_key().expect("release.pub must compile in a valid key");
    }
}
