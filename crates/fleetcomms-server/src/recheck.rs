//! Re-checking Discord roles without a bot: the server keeps each person's
//! Discord sign-in tokens (sealed with a key derived from the token secret)
//! and asks Discord for their membership again, at most every
//! [`RECHECK_MS`]. If Discord cannot confirm someone's roles for
//! [`MAX_AGE_MS`], their session ends and they sign in again.

use crate::AppState;
use crate::db::{self, now};
use crate::discord::{Membership, UserTokens};
use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use sqlx::Row;

/// How often roles are re-checked with a stored token.
pub const RECHECK_MS: i64 = 15 * 60 * 1000;
/// How old the last confirmed roles may be before a refresh is refused.
pub const MAX_AGE_MS: i64 = 24 * 60 * 60 * 1000;

fn key(s: &AppState) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"fleetcomms discord tokens v1\n");
    h.update(s.cfg.token_secret.as_bytes());
    h.finalize().into()
}

/// Keep a user's Discord tokens (after sign-in or a token refresh).
pub async fn save(s: &AppState, user_id: &str, t: &UserTokens) -> Result<()> {
    let sealed = fleetcomms_mls::seal::seal(&key(s), &serde_json::to_vec(t)?, user_id.as_bytes());
    // Renew a little early.
    let expires = now() + t.expires_in as i64 - 300;
    sqlx::query(
        "INSERT INTO discord_tokens (user_id, sealed, access_expires_at) VALUES (?, ?, ?)
         ON CONFLICT (user_id) DO UPDATE SET sealed = excluded.sealed,
             access_expires_at = excluded.access_expires_at",
    )
    .bind(user_id)
    .bind(sealed)
    .bind(expires)
    .execute(&s.db)
    .await?;
    Ok(())
}

pub async fn forget(s: &AppState, user_id: &str) -> Result<()> {
    sqlx::query("DELETE FROM discord_tokens WHERE user_id = ?")
        .bind(user_id)
        .execute(&s.db)
        .await?;
    Ok(())
}

async fn load(s: &AppState, user_id: &str) -> Result<Option<(UserTokens, i64)>> {
    let Some(row) =
        sqlx::query("SELECT sealed, access_expires_at FROM discord_tokens WHERE user_id = ?")
            .bind(user_id)
            .fetch_optional(&s.db)
            .await?
    else {
        return Ok(None);
    };
    let sealed: Vec<u8> = row.get("sealed");
    let plain = fleetcomms_mls::seal::open(&key(s), &sealed, user_id.as_bytes())
        .context("stored Discord tokens do not open (token secret changed?)")?;
    Ok(Some((
        serde_json::from_slice(&plain)?,
        row.get("access_expires_at"),
    )))
}

/// The user's membership as Discord sees it now, with their stored token.
/// `None` when no token is stored (signed in before tokens were kept).
pub async fn membership(s: &AppState, user_id: &str) -> Result<Option<Membership>> {
    let Some((mut t, expires)) = load(s, user_id).await? else {
        return Ok(None);
    };
    if now() >= expires {
        let refresh = t
            .refresh_token
            .clone()
            .context("the Discord token ran out and cannot be renewed")?;
        match s.discord.refresh_user_token(&refresh).await {
            Ok(new) => {
                t = new;
                save(s, user_id, &t).await?;
            }
            Err(e) => {
                // Refused for good (access revoked in Discord): drop it.
                forget(s, user_id).await?;
                return Err(e);
            }
        }
    }
    Ok(Some(
        s.discord.member_with_user_token(&t.access_token).await?,
    ))
}

/// Should this refresh ask Discord (by stored token) now?
pub fn due(user: &db::User) -> bool {
    db::stamp() - user.role_checked_at >= RECHECK_MS
}

/// Are the last confirmed roles too old to keep working on?
pub fn too_old(user: &db::User) -> bool {
    db::stamp() - user.role_checked_at >= MAX_AGE_MS
}
