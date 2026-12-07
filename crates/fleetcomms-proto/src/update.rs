//! Signed updates. Each release carries `latest.json` (this manifest) and
//! `latest.json.sig`, an Ed25519 signature over [`CONTEXT`] followed by the
//! manifest's exact bytes. The client holds the public key from build time,
//! checks the signature, then the downloaded program's size and SHA-256,
//! before it replaces anything. The private key lives only in the release
//! workflow's secrets.

use base64::Engine;
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Signed together with the manifest, so the key signs nothing else by accident.
pub const CONTEXT: &[u8] = b"fleetcomms-update-v1\n";

/// What a release offers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    /// e.g. "0.2.0"
    pub version: String,
    /// The program's file name in the release, e.g. "fleetcomms.exe".
    pub file: String,
    pub size: u64,
    /// Lowercase hex.
    pub sha256: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum UpdateError {
    BadKey,
    BadSignature,
    BadManifest(String),
    WrongFile,
}

impl std::fmt::Display for UpdateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UpdateError::BadKey => f.write_str("the update key is not valid"),
            UpdateError::BadSignature => {
                f.write_str("the update is not signed by Fleetcomms' release key")
            }
            UpdateError::BadManifest(e) => write!(f, "the update description is unreadable: {e}"),
            UpdateError::WrongFile => {
                f.write_str("the downloaded program does not match its signed description")
            }
        }
    }
}

impl std::error::Error for UpdateError {}

fn b64() -> base64::engine::GeneralPurpose {
    base64::engine::general_purpose::STANDARD
}

fn message(manifest: &[u8]) -> Vec<u8> {
    let mut m = CONTEXT.to_vec();
    m.extend_from_slice(manifest);
    m
}

/// Sign manifest bytes with a base64 private key; returns the base64 signature.
pub fn sign(manifest: &[u8], private_key_b64: &str) -> Result<String, UpdateError> {
    let bytes = b64()
        .decode(private_key_b64.trim())
        .map_err(|_| UpdateError::BadKey)?;
    let arr: [u8; 32] = bytes.try_into().map_err(|_| UpdateError::BadKey)?;
    let key = SigningKey::from_bytes(&arr);
    Ok(b64().encode(key.sign(&message(manifest)).to_bytes()))
}

/// The base64 public key for a base64 private key.
pub fn public_key(private_key_b64: &str) -> Result<String, UpdateError> {
    let bytes = b64()
        .decode(private_key_b64.trim())
        .map_err(|_| UpdateError::BadKey)?;
    let arr: [u8; 32] = bytes.try_into().map_err(|_| UpdateError::BadKey)?;
    Ok(b64().encode(SigningKey::from_bytes(&arr).verifying_key().as_bytes()))
}

/// Check the signature and read the manifest.
pub fn verify(
    manifest: &[u8],
    signature_b64: &str,
    public_key_b64: &str,
) -> Result<Manifest, UpdateError> {
    let pk: [u8; 32] = b64()
        .decode(public_key_b64.trim())
        .map_err(|_| UpdateError::BadKey)?
        .try_into()
        .map_err(|_| UpdateError::BadKey)?;
    let key = VerifyingKey::from_bytes(&pk).map_err(|_| UpdateError::BadKey)?;
    let sig: [u8; 64] = b64()
        .decode(signature_b64.trim())
        .map_err(|_| UpdateError::BadSignature)?
        .try_into()
        .map_err(|_| UpdateError::BadSignature)?;
    key.verify(&message(manifest), &Signature::from_bytes(&sig))
        .map_err(|_| UpdateError::BadSignature)?;
    let m: Manifest =
        serde_json::from_slice(manifest).map_err(|e| UpdateError::BadManifest(e.to_string()))?;
    if parse_version(&m.version).is_none() || m.file.contains(['/', '\\']) || m.file.is_empty() {
        return Err(UpdateError::BadManifest(
            "unexpected version or file name".into(),
        ));
    }
    Ok(m)
}

/// Whether the downloaded bytes are the program the manifest describes.
pub fn check_file(m: &Manifest, bytes: &[u8]) -> Result<(), UpdateError> {
    if bytes.len() as u64 != m.size || sha256_hex(bytes) != m.sha256.to_ascii_lowercase() {
        return Err(UpdateError::WrongFile);
    }
    Ok(())
}

/// Checks a download against its manifest while it streams in.
#[derive(Default)]
pub struct Download {
    hash: Sha256,
    len: u64,
}

impl Download {
    /// Add a piece; refuses as soon as the download is longer than the
    /// manifest says.
    pub fn add(&mut self, m: &Manifest, piece: &[u8]) -> Result<(), UpdateError> {
        self.len += piece.len() as u64;
        if self.len > m.size {
            return Err(UpdateError::WrongFile);
        }
        self.hash.update(piece);
        Ok(())
    }

    /// The whole download: right length and hash.
    pub fn finish(self, m: &Manifest) -> Result<(), UpdateError> {
        let hex: String = self
            .hash
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        if self.len != m.size || hex != m.sha256.to_ascii_lowercase() {
            return Err(UpdateError::WrongFile);
        }
        Ok(())
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// "1.2.3" (a leading "v" allowed) as numbers.
pub fn parse_version(v: &str) -> Option<(u64, u64, u64)> {
    let mut it = v.trim().trim_start_matches('v').split('.');
    let p = |s: Option<&str>| s?.parse::<u64>().ok();
    let r = (p(it.next())?, p(it.next())?, p(it.next())?);
    it.next().is_none().then_some(r)
}

/// Whether `offered` is newer than `current`.
pub fn is_newer(offered: &str, current: &str) -> bool {
    match (parse_version(offered), parse_version(current)) {
        (Some(a), Some(b)) => a > b,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "AQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyA=";

    fn manifest(bytes: &[u8]) -> Vec<u8> {
        serde_json::to_vec(&Manifest {
            version: "0.2.0".into(),
            file: "fleetcomms.exe".into(),
            size: bytes.len() as u64,
            sha256: sha256_hex(bytes),
        })
        .unwrap()
    }

    #[test]
    fn signed_manifest_verifies_and_checks_the_file() {
        let exe = b"MZ pretend program";
        let m = manifest(exe);
        let sig = sign(&m, KEY).unwrap();
        let pk = public_key(KEY).unwrap();
        let got = verify(&m, &sig, &pk).unwrap();
        assert_eq!(got.version, "0.2.0");
        assert_eq!(check_file(&got, exe), Ok(()));
        assert_eq!(
            check_file(&got, b"MZ something else!"),
            Err(UpdateError::WrongFile)
        );
    }

    #[test]
    fn tampering_or_another_key_is_refused() {
        let m = manifest(b"x");
        let sig = sign(&m, KEY).unwrap();
        let pk = public_key(KEY).unwrap();
        let mut changed = m.clone();
        changed[5] ^= 1;
        assert_eq!(verify(&changed, &sig, &pk), Err(UpdateError::BadSignature));
        let other = public_key("ICEiIyQlJicoKSorLC0uLzAxMjM0NTY3ODk6Ozw9Pj8=").unwrap();
        assert_eq!(verify(&m, &sig, &other), Err(UpdateError::BadSignature));
        // A plain signature over the manifest alone, without the context, is refused.
        let bytes = b64().decode(KEY).unwrap();
        let key = SigningKey::from_bytes(&bytes.try_into().unwrap());
        let bare = b64().encode(key.sign(&m).to_bytes());
        assert_eq!(verify(&m, &bare, &pk), Err(UpdateError::BadSignature));
    }

    #[test]
    fn versions_compare_as_numbers() {
        assert!(is_newer("0.10.0", "0.9.9"));
        assert!(is_newer("v1.0.0", "0.9.0"));
        assert!(!is_newer("0.2.0", "0.2.0"));
        assert!(!is_newer("0.2", "0.1.0"));
        assert!(!is_newer("0.2.0-beta", "0.1.0"));
    }
}
