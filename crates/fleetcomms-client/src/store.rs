//! Local client state: the device key and the org session.
//!
//! The device key is generated once and never leaves this machine; only its
//! public half is sent to the org server. Files live in the per-user config dir
//! (`%APPDATA%\fleetcomms` on Windows).
//! TODO(step 7): protect both files with DPAPI on Windows.

use anyhow::{Context, Result};
use ed25519_dalek::SigningKey;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub fn dir() -> Result<PathBuf> {
    if let Ok(d) = std::env::var("FLEETCOMMS_HOME") {
        return Ok(PathBuf::from(d));
    }
    let dirs = directories::ProjectDirs::from("org", "Fleetcomms", "fleetcomms")
        .context("no home directory to store settings in")?;
    Ok(dirs.config_dir().to_path_buf())
}

fn write_private(path: &PathBuf, bytes: &[u8]) -> Result<()> {
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p)?;
    }
    std::fs::write(path, bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// Load the device key, creating it on first use.
pub fn device_key() -> Result<SigningKey> {
    let path = dir()?.join("device.key");
    if let Ok(bytes) = std::fs::read(&path) {
        let arr: [u8; 32] = bytes
            .as_slice()
            .try_into()
            .context("device.key is corrupt")?;
        return Ok(SigningKey::from_bytes(&arr));
    }
    let key = SigningKey::generate(&mut rand::rngs::OsRng);
    write_private(&path, key.as_bytes())?;
    Ok(key)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub server: String,
    pub refresh_token: String,
    pub user: fleetcomms_proto::UserInfo,
}

pub fn load_session() -> Result<Option<Session>> {
    let path = dir()?.join("session.json");
    match std::fs::read(&path) {
        Ok(b) => Ok(Some(
            serde_json::from_slice(&b).context("session.json is corrupt")?,
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub fn save_session(s: &Session) -> Result<()> {
    write_private(&dir()?.join("session.json"), &serde_json::to_vec_pretty(s)?)
}

pub fn clear_session() -> Result<()> {
    match std::fs::remove_file(dir()?.join("session.json")) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}
