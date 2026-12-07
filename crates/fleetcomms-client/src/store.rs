//! Local client state: the device key and the org session.
//!
//! The device key is generated once and never leaves this machine; only its
//! public half is sent to the org server. Files live in the per-user config dir
//! (`%APPDATA%\fleetcomms` on Windows).
//!
//! On Windows both files are sealed with DPAPI: only the same Windows user on
//! the same PC can open them, so a copied file is useless elsewhere. Files
//! from before sealing are read as they are and sealed on the next write.

use anyhow::{Context, Result};
use ed25519_dalek::SigningKey;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub fn dir() -> Result<PathBuf> {
    if let Ok(d) = std::env::var("FLEETCOMMS_HOME") {
        return Ok(PathBuf::from(d));
    }
    let dirs = directories::ProjectDirs::from("org", "Fleetcomms", "fleetcomms")
        .context("no home directory to store settings in")?;
    Ok(dirs.config_dir().to_path_buf())
}

/// Marks a sealed file.
const SEALED: &[u8] = b"FCDPAPI1";

/// Seal secret bytes for this Windows user (elsewhere: as they are).
fn seal(bytes: &[u8]) -> Result<Vec<u8>> {
    #[cfg(windows)]
    {
        let mut out = SEALED.to_vec();
        out.extend(dpapi::protect(bytes)?);
        Ok(out)
    }
    #[cfg(not(windows))]
    {
        Ok(bytes.to_vec())
    }
}

/// Open a secret file's bytes; `true` when they were sealed.
fn unseal(raw: Vec<u8>) -> Result<(Vec<u8>, bool)> {
    match raw.strip_prefix(SEALED) {
        #[cfg(windows)]
        Some(sealed) => Ok((dpapi::unprotect(sealed)?, true)),
        #[cfg(not(windows))]
        Some(_) => anyhow::bail!("this file was sealed by Windows and only opens there"),
        None => Ok((raw, false)),
    }
}

/// Read a secret file. A file from before sealing is sealed now (Windows).
fn read_private(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    let raw = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let (bytes, sealed) = unseal(raw).map_err(std::io::Error::other)?;
    if !sealed
        && cfg!(windows)
        && let Err(e) = write_private(path, &bytes)
    {
        tracing::warn!(error = %e, file = %path.display(), "could not seal");
    }
    Ok(Some(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_files_from_before_sealing_still_read() {
        let (bytes, sealed) = unseal(b"{\"server\":1}".to_vec()).unwrap();
        assert_eq!(bytes, b"{\"server\":1}");
        assert!(!sealed);
    }

    #[cfg(not(windows))]
    #[test]
    fn sealed_files_only_open_on_windows() {
        let mut raw = SEALED.to_vec();
        raw.extend_from_slice(b"xyz");
        assert!(unseal(raw).is_err());
    }
}

#[cfg(windows)]
mod dpapi {
    use anyhow::{Result, bail};
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    };

    /// Ties the sealed files to Fleetcomms as well as to the Windows user.
    const ENTROPY: &[u8] = b"fleetcomms local secrets v1";

    fn blob(b: &[u8]) -> CRYPT_INTEGER_BLOB {
        CRYPT_INTEGER_BLOB {
            cbData: b.len() as u32,
            pbData: b.as_ptr() as *mut u8,
        }
    }

    /// Copy DPAPI's output and free it.
    fn take(out: CRYPT_INTEGER_BLOB) -> Vec<u8> {
        // SAFETY: DPAPI returned a buffer of cbData bytes that we own and free once.
        let v = unsafe { std::slice::from_raw_parts(out.pbData, out.cbData as usize) }.to_vec();
        unsafe { LocalFree(out.pbData as _) };
        v
    }

    pub fn protect(data: &[u8]) -> Result<Vec<u8>> {
        let input = blob(data);
        let entropy = blob(ENTROPY);
        let mut out = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };
        // SAFETY: all pointers are valid for the call; DPAPI fills `out`.
        let ok = unsafe {
            CryptProtectData(
                &input,
                std::ptr::null(),
                &entropy,
                std::ptr::null(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        };
        if ok == 0 {
            bail!(
                "Windows could not protect the file: {}",
                std::io::Error::last_os_error()
            );
        }
        Ok(take(out))
    }

    pub fn unprotect(data: &[u8]) -> Result<Vec<u8>> {
        let input = blob(data);
        let entropy = blob(ENTROPY);
        let mut out = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };
        // SAFETY: as above.
        let ok = unsafe {
            CryptUnprotectData(
                &input,
                std::ptr::null_mut(),
                &entropy,
                std::ptr::null(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        };
        if ok == 0 {
            bail!(
                "Windows could not open the file (made by another Windows user or PC?): {}",
                std::io::Error::last_os_error()
            );
        }
        Ok(take(out))
    }
}

/// Write a secret file: a private temporary file (mode 0600 from creation on
/// Unix) renamed over the target, so the contents are never readable by others
/// and a crash never leaves a half-written file.
fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let bytes = &seal(bytes)?[..];
    let dir = path.parent().context("file has no parent directory")?;
    std::fs::create_dir_all(dir)?;
    let tmp = path.with_extension("tmp");
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Load the device key, creating it only if none exists yet. Any other read
/// error is returned, so a temporary problem never replaces the device identity.
pub fn device_key() -> Result<SigningKey> {
    let path = dir()?.join("device.key");
    match read_private(&path) {
        Ok(Some(bytes)) => {
            let arr: [u8; 32] = bytes
                .as_slice()
                .try_into()
                .context("device.key is corrupt")?;
            Ok(SigningKey::from_bytes(&arr))
        }
        Ok(None) => {
            let key = SigningKey::generate(&mut rand::rngs::OsRng);
            write_private(&path, key.as_bytes())?;
            Ok(key)
        }
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// A secret file in the config dir (sealed on Windows), if it exists.
pub fn load_secret(name: &str) -> Result<Option<Vec<u8>>> {
    let path = dir()?.join(name);
    read_private(&path).with_context(|| format!("reading {}", path.display()))
}

pub fn save_secret(name: &str, bytes: &[u8]) -> Result<()> {
    write_private(&dir()?.join(name), bytes)
}

/// Holds a lock file in the config dir: one Fleetcomms process (or task)
/// at a time changes the files it guards. Released when dropped.
pub struct FileLock(#[allow(dead_code)] std::fs::File);

impl FileLock {
    /// Wait (up to `patience`) for the lock.
    pub async fn take(name: &str, patience: std::time::Duration) -> Result<Self> {
        let dir = dir()?;
        std::fs::create_dir_all(&dir)?;
        let f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join(name))?;
        let until = std::time::Instant::now() + patience;
        loop {
            match f.try_lock() {
                Ok(()) => return Ok(Self(f)),
                Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < until => {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
                Err(std::fs::TryLockError::WouldBlock) => {
                    anyhow::bail!("another Fleetcomms is busy with {name}")
                }
                Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub server: String,
    pub refresh_token: String,
    pub user: fleetcomms_proto::UserInfo,
}

pub fn load_session() -> Result<Option<Session>> {
    let path = dir()?.join("session.json");
    match read_private(&path) {
        Ok(Some(b)) => Ok(Some(
            serde_json::from_slice(&b).context("session.json is corrupt")?,
        )),
        Ok(None) => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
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
