//! Org session tokens and the request extractor that checks them.

use crate::AppState;
use crate::error::ApiError;
use anyhow::Result;
use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use ed25519_dalek::{Signature, VerifyingKey};
use fleetcomms_proto::AppRole;
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation};
use serde::{Deserialize, Serialize};

const ISSUER: &str = "fleetcomms";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Claims {
    pub iss: String,
    /// Org user id.
    pub sub: String,
    /// Session id; checked against the database on every request so
    /// revocation (leaving the Discord server, kicks) is immediate.
    pub sid: String,
    pub role: AppRole,
    pub name: String,
    pub exp: u64,
    pub iat: u64,
}

#[derive(Clone)]
pub struct TokenKeys {
    enc: EncodingKey,
    dec: DecodingKey,
    pub ttl_secs: u64,
}

impl TokenKeys {
    pub fn new(secret: &str, ttl_secs: u64) -> Self {
        Self {
            enc: EncodingKey::from_secret(secret.as_bytes()),
            dec: DecodingKey::from_secret(secret.as_bytes()),
            ttl_secs,
        }
    }

    pub fn issue(
        &self,
        user_id: &str,
        session_id: &str,
        role: AppRole,
        name: &str,
    ) -> Result<String> {
        let now = crate::db::now() as u64;
        let claims = Claims {
            iss: ISSUER.into(),
            sub: user_id.into(),
            sid: session_id.into(),
            role,
            name: name.into(),
            iat: now,
            exp: now + self.ttl_secs,
        };
        Ok(jsonwebtoken::encode(
            &Header::new(Algorithm::HS256),
            &claims,
            &self.enc,
        )?)
    }

    pub fn verify(&self, token: &str) -> Result<Claims> {
        let mut v = Validation::new(Algorithm::HS256);
        v.set_issuer(&[ISSUER]);
        v.leeway = 5;
        Ok(jsonwebtoken::decode::<Claims>(token, &self.dec, &v)?.claims)
    }
}

/// An authenticated caller. Extracting it checks the bearer token's signature,
/// expiry, and that the session is still active.
#[derive(Debug, Clone)]
pub struct AuthUser(pub Claims);

impl FromRequestParts<AppState> for AuthUser {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let token = parts
            .headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .ok_or(ApiError::Unauthorized)?;
        let claims = state
            .tokens
            .verify(token)
            .map_err(|_| ApiError::Unauthorized)?;
        // A token minted before a role change is refused, so the client
        // refreshes and gets one with the current role.
        let role = crate::db::active_session_role(&state.db, &claims.sid).await?;
        if role != Some(claims.role) {
            return Err(ApiError::Unauthorized);
        }
        Ok(AuthUser(claims))
    }
}

/// Check that the client holds the device key it presents.
/// Returns the raw 32-byte public key.
pub fn verify_device_proof(
    public_key_b64: &str,
    signature_b64: &str,
    code: &str,
) -> Result<Vec<u8>, ApiError> {
    let bad = || ApiError::BadRequest("invalid device key or signature".into());
    let pk_bytes = fleetcomms_proto::unb64(public_key_b64).map_err(|_| bad())?;
    let pk_arr: [u8; 32] = pk_bytes.as_slice().try_into().map_err(|_| bad())?;
    let key = VerifyingKey::from_bytes(&pk_arr).map_err(|_| bad())?;
    let sig_bytes = fleetcomms_proto::unb64(signature_b64).map_err(|_| bad())?;
    let sig = Signature::from_slice(&sig_bytes).map_err(|_| bad())?;
    if key.is_weak() {
        return Err(bad());
    }
    key.verify_strict(&fleetcomms_proto::proof_message(code), &sig)
        .map_err(|_| bad())?;
    Ok(pk_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    #[test]
    fn token_round_trip_and_tamper() {
        let k = TokenKeys::new(&"a".repeat(32), 60);
        let t = k.issue("discord:1", "sid", AppRole::Member, "Ace").unwrap();
        let c = k.verify(&t).unwrap();
        assert_eq!(c.sub, "discord:1");
        assert_eq!(c.role, AppRole::Member);
        let other = TokenKeys::new(&"b".repeat(32), 60);
        assert!(other.verify(&t).is_err());
    }

    #[test]
    fn device_proof() {
        let sk = SigningKey::from_bytes(&[7u8; 32]);
        let pk = fleetcomms_proto::b64(sk.verifying_key().as_bytes());
        let sig =
            fleetcomms_proto::b64(&sk.sign(&fleetcomms_proto::proof_message("abc")).to_bytes());
        assert!(verify_device_proof(&pk, &sig, "abc").is_ok());
        assert!(verify_device_proof(&pk, &sig, "abd").is_err());
    }
}
