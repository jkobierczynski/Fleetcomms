//! SQLite storage. Secrets (refresh tokens, login codes, invite codes) are
//! stored only as SHA-256 hashes.

use anyhow::Result;
use fleetcomms_proto::{AppRole, Channel, Group, key_fingerprint};
use rand::RngCore;
use sha2::{Digest, Sha256};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::{Row, SqlitePool};
use std::str::FromStr;

pub type Db = SqlitePool;

pub async fn connect(url: &str) -> Result<Db> {
    let opts = SqliteConnectOptions::from_str(url)?
        .create_if_missing(true)
        .foreign_keys(true)
        .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal);
    let pool = SqlitePoolOptions::new()
        .max_connections(8)
        .connect_with(opts)
        .await?;
    sqlx::migrate!("./migrations").run(&pool).await?;
    Ok(pool)
}

pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// A fresh random secret, base64url (256 bits).
pub fn random_secret() -> String {
    let mut b = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut b);
    fleetcomms_proto::b64(&b)
}

/// A short invite code people can type: 4 groups of 4 from an unambiguous alphabet (80 bits).
pub fn random_invite_code() -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let mut rng = rand::thread_rng();
    (0..4)
        .map(|_| {
            (0..4)
                .map(|_| ALPHABET[(rng.next_u32() as usize) % ALPHABET.len()] as char)
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("-")
}

pub fn hash(secret: &str) -> Vec<u8> {
    Sha256::digest(secret.as_bytes()).to_vec()
}

/// Invite codes are typed by people: ignore case and surrounding whitespace.
fn normalize_invite(code: &str) -> String {
    code.trim().to_ascii_uppercase()
}

#[derive(Debug, Clone)]
pub struct User {
    pub id: String,
    pub discord_id: Option<String>,
    pub display_name: String,
    pub role: AppRole,
    pub role_checked_at: i64,
    pub device_public_key: Option<Vec<u8>>,
    pub disabled: bool,
}

impl User {
    pub fn info(&self) -> fleetcomms_proto::UserInfo {
        fleetcomms_proto::UserInfo {
            id: self.id.clone(),
            display_name: self.display_name.clone(),
            role: self.role,
            key_fingerprint: self.device_public_key.as_deref().map(key_fingerprint),
        }
    }
}

fn row_to_user(r: &sqlx::sqlite::SqliteRow) -> Result<User> {
    let role: String = r.try_get("role")?;
    Ok(User {
        id: r.try_get("id")?,
        discord_id: r.try_get("discord_id")?,
        display_name: r.try_get("display_name")?,
        role: role.parse().map_err(anyhow::Error::msg)?,
        role_checked_at: r.try_get("role_checked_at")?,
        device_public_key: r.try_get("device_public_key")?,
        disabled: r.try_get::<i64, _>("disabled")? != 0,
    })
}

pub async fn get_user(db: &Db, id: &str) -> Result<Option<User>> {
    let row = sqlx::query("SELECT * FROM users WHERE id = ?")
        .bind(id)
        .fetch_optional(db)
        .await?;
    row.as_ref().map(row_to_user).transpose()
}

pub async fn get_user_by_discord(db: &Db, discord_id: &str) -> Result<Option<User>> {
    let row = sqlx::query("SELECT * FROM users WHERE discord_id = ?")
        .bind(discord_id)
        .fetch_optional(db)
        .await?;
    row.as_ref().map(row_to_user).transpose()
}

/// Create or refresh a Discord-backed user after a successful membership check.
/// Re-enables a user who left and came back.
pub async fn upsert_discord_user(
    db: &Db,
    discord_id: &str,
    display_name: &str,
    role: AppRole,
) -> Result<User> {
    let id = format!("discord:{discord_id}");
    let t = now();
    sqlx::query(
        "INSERT INTO users (id, discord_id, display_name, role, role_checked_at, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?5)
         ON CONFLICT(id) DO UPDATE SET display_name = ?3, role = ?4, role_checked_at = ?5, disabled = 0",
    )
    .bind(&id)
    .bind(discord_id)
    .bind(display_name)
    .bind(role.as_str())
    .bind(t)
    .execute(db)
    .await?;
    Ok(get_user(db, &id).await?.expect("just inserted"))
}

pub async fn create_local_user(
    db: &Db,
    display_name: &str,
    role: AppRole,
    device_key: &[u8],
) -> Result<User> {
    let id = format!("local:{}", uuid::Uuid::new_v4());
    let t = now();
    sqlx::query(
        "INSERT INTO users (id, display_name, role, role_checked_at, device_public_key, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?4)",
    )
    .bind(&id)
    .bind(display_name)
    .bind(role.as_str())
    .bind(t)
    .bind(device_key)
    .execute(db)
    .await?;
    Ok(get_user(db, &id).await?.expect("just inserted"))
}

pub async fn set_user_role(
    db: &Db,
    id: &str,
    role: AppRole,
    display_name: Option<&str>,
) -> Result<()> {
    sqlx::query(
        "UPDATE users SET role = ?2, role_checked_at = ?3, display_name = COALESCE(?4, display_name) WHERE id = ?1",
    )
    .bind(id)
    .bind(role.as_str())
    .bind(now())
    .bind(display_name)
    .execute(db)
    .await?;
    Ok(())
}

pub async fn set_device_key(db: &Db, id: &str, key: &[u8]) -> Result<()> {
    sqlx::query("UPDATE users SET device_public_key = ?2 WHERE id = ?1")
        .bind(id)
        .bind(key)
        .execute(db)
        .await?;
    Ok(())
}

/// Disable a user and revoke all their sessions.
pub async fn disable_user(db: &Db, id: &str) -> Result<()> {
    let mut tx = db.begin().await?;
    sqlx::query("UPDATE users SET disabled = 1 WHERE id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE sessions SET revoked = 1 WHERE user_id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

pub async fn revoke_user_sessions(db: &Db, id: &str) -> Result<()> {
    sqlx::query("UPDATE sessions SET revoked = 1 WHERE user_id = ?")
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

// --- sessions ---------------------------------------------------------------

/// Create a session; returns (session id, refresh token).
pub async fn create_session(db: &Db, user_id: &str, ttl_days: u64) -> Result<(String, String)> {
    let id = uuid::Uuid::new_v4().to_string();
    let refresh = random_secret();
    let t = now();
    sqlx::query(
        "INSERT INTO sessions (id, user_id, refresh_hash, expires_at, created_at) VALUES (?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(user_id)
    .bind(hash(&refresh))
    .bind(t + (ttl_days as i64) * 86_400)
    .bind(t)
    .execute(db)
    .await?;
    Ok((id, refresh))
}

/// Swap a refresh token for a new one. Returns (session id, user id, new refresh token).
/// A reused (already rotated) token matches nothing, so it fails.
pub async fn rotate_refresh(
    db: &Db,
    refresh: &str,
    ttl_days: u64,
) -> Result<Option<(String, String, String)>> {
    let new_refresh = random_secret();
    let t = now();
    let row = sqlx::query(
        "UPDATE sessions SET refresh_hash = ?2, expires_at = ?3
         WHERE refresh_hash = ?1 AND revoked = 0 AND expires_at > ?4
         RETURNING id, user_id",
    )
    .bind(hash(refresh))
    .bind(hash(&new_refresh))
    .bind(t + (ttl_days as i64) * 86_400)
    .bind(t)
    .fetch_optional(db)
    .await?;
    Ok(match row {
        Some(r) => Some((r.try_get("id")?, r.try_get("user_id")?, new_refresh)),
        None => None,
    })
}

pub async fn session_is_active(db: &Db, session_id: &str) -> Result<bool> {
    let row = sqlx::query(
        "SELECT 1 FROM sessions s JOIN users u ON u.id = s.user_id
         WHERE s.id = ? AND s.revoked = 0 AND s.expires_at > ? AND u.disabled = 0",
    )
    .bind(session_id)
    .bind(now())
    .fetch_optional(db)
    .await?;
    Ok(row.is_some())
}

pub async fn revoke_session(db: &Db, session_id: &str) -> Result<()> {
    sqlx::query("UPDATE sessions SET revoked = 1 WHERE id = ?")
        .bind(session_id)
        .execute(db)
        .await?;
    Ok(())
}

// --- OAuth state and login codes ---------------------------------------------

pub async fn put_oauth_state(
    db: &Db,
    state: &str,
    client_port: u16,
    client_state: &str,
) -> Result<()> {
    let t = now();
    sqlx::query("DELETE FROM oauth_states WHERE expires_at < ?")
        .bind(t)
        .execute(db)
        .await?;
    sqlx::query("INSERT INTO oauth_states (state, client_port, client_state, expires_at) VALUES (?, ?, ?, ?)")
        .bind(state)
        .bind(client_port as i64)
        .bind(client_state)
        .bind(t + 600)
        .execute(db)
        .await?;
    Ok(())
}

/// Consume an OAuth state; returns (client port, client state).
pub async fn take_oauth_state(db: &Db, state: &str) -> Result<Option<(u16, String)>> {
    let row = sqlx::query(
        "DELETE FROM oauth_states WHERE state = ? AND expires_at > ? RETURNING client_port, client_state",
    )
    .bind(state)
    .bind(now())
    .fetch_optional(db)
    .await?;
    Ok(match row {
        Some(r) => Some((
            r.try_get::<i64, _>("client_port")? as u16,
            r.try_get("client_state")?,
        )),
        None => None,
    })
}

pub async fn put_login_code(db: &Db, user_id: &str) -> Result<String> {
    let code = random_secret();
    let t = now();
    sqlx::query("DELETE FROM login_codes WHERE expires_at < ?")
        .bind(t)
        .execute(db)
        .await?;
    sqlx::query("INSERT INTO login_codes (code_hash, user_id, expires_at) VALUES (?, ?, ?)")
        .bind(hash(&code))
        .bind(user_id)
        .bind(t + 120)
        .execute(db)
        .await?;
    Ok(code)
}

pub async fn take_login_code(db: &Db, code: &str) -> Result<Option<String>> {
    let row = sqlx::query(
        "DELETE FROM login_codes WHERE code_hash = ? AND expires_at > ? RETURNING user_id",
    )
    .bind(hash(code))
    .bind(now())
    .fetch_optional(db)
    .await?;
    Ok(match row {
        Some(r) => Some(r.try_get("user_id")?),
        None => None,
    })
}

// --- invites ----------------------------------------------------------------

pub async fn create_invite(
    db: &Db,
    role: AppRole,
    created_by: &str,
    hours: u32,
) -> Result<(String, i64)> {
    let code = random_invite_code();
    let expires_at = now() + hours as i64 * 3600;
    sqlx::query(
        "INSERT INTO invites (code_hash, role, created_by, expires_at) VALUES (?, ?, ?, ?)",
    )
    .bind(hash(&code))
    .bind(role.as_str())
    .bind(created_by)
    .bind(expires_at)
    .execute(db)
    .await?;
    Ok((code, expires_at))
}

/// Mark an invite as redeemed and return its role, or `None` if it is unknown,
/// expired or already used.
pub async fn redeem_invite(db: &Db, code: &str, redeemed_by: &str) -> Result<Option<AppRole>> {
    let t = now();
    let row = sqlx::query(
        "UPDATE invites SET redeemed_by = ?2, redeemed_at = ?3
         WHERE code_hash = ?1 AND redeemed_by IS NULL AND expires_at > ?3
         RETURNING role",
    )
    .bind(hash(&normalize_invite(code)))
    .bind(redeemed_by)
    .bind(t)
    .fetch_optional(db)
    .await?;
    match row {
        Some(r) => {
            let role: String = r.try_get("role")?;
            Ok(Some(role.parse().map_err(anyhow::Error::msg)?))
        }
        None => Ok(None),
    }
}

// --- channels and groups ------------------------------------------------------

pub async fn list_channels(db: &Db) -> Result<Vec<Channel>> {
    let chans = sqlx::query("SELECT id, name FROM channels ORDER BY created_at")
        .fetch_all(db)
        .await?;
    let groups =
        sqlx::query("SELECT id, channel_id, name, guests_may_talk FROM groups ORDER BY created_at")
            .fetch_all(db)
            .await?;
    let mut out = Vec::new();
    for c in chans {
        let cid: String = c.try_get("id")?;
        let mut gs = Vec::new();
        for g in groups
            .iter()
            .filter(|g| g.get::<String, _>("channel_id") == cid)
        {
            gs.push(Group {
                id: g.try_get("id")?,
                name: g.try_get("name")?,
                guests_may_talk: g.try_get::<i64, _>("guests_may_talk")? != 0,
            });
        }
        out.push(Channel {
            id: cid,
            name: c.try_get("name")?,
            groups: gs,
        });
    }
    Ok(out)
}

pub async fn create_channel(db: &Db, name: &str) -> Result<Channel> {
    let id = format!("ch_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
    sqlx::query("INSERT INTO channels (id, name, created_at) VALUES (?, ?, ?)")
        .bind(&id)
        .bind(name)
        .bind(now())
        .execute(db)
        .await?;
    Ok(Channel {
        id,
        name: name.to_string(),
        groups: vec![],
    })
}

pub async fn create_group(
    db: &Db,
    channel_id: &str,
    name: &str,
    guests_may_talk: bool,
) -> Result<Group> {
    let id = format!("gr_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
    sqlx::query("INSERT INTO groups (id, channel_id, name, guests_may_talk, created_at) VALUES (?, ?, ?, ?, ?)")
        .bind(&id)
        .bind(channel_id)
        .bind(name)
        .bind(guests_may_talk as i64)
        .bind(now())
        .execute(db)
        .await?;
    Ok(Group {
        id,
        name: name.to_string(),
        guests_may_talk,
    })
}

pub async fn get_group(db: &Db, group_id: &str) -> Result<Option<(Group, String)>> {
    let row = sqlx::query("SELECT id, channel_id, name, guests_may_talk FROM groups WHERE id = ?")
        .bind(group_id)
        .fetch_optional(db)
        .await?;
    Ok(match row {
        Some(g) => Some((
            Group {
                id: g.try_get("id")?,
                name: g.try_get("name")?,
                guests_may_talk: g.try_get::<i64, _>("guests_may_talk")? != 0,
            },
            g.try_get("channel_id")?,
        )),
        None => None,
    })
}

pub async fn channel_exists(db: &Db, channel_id: &str) -> Result<bool> {
    Ok(sqlx::query("SELECT 1 FROM channels WHERE id = ?")
        .bind(channel_id)
        .fetch_optional(db)
        .await?
        .is_some())
}

// --- audit log ----------------------------------------------------------------

pub async fn audit(db: &Db, actor: &str, action: &str, detail: &str) {
    let res = sqlx::query("INSERT INTO audit_log (at, actor, action, detail) VALUES (?, ?, ?, ?)")
        .bind(now())
        .bind(actor)
        .bind(action)
        .bind(detail)
        .execute(db)
        .await;
    if let Err(e) = res {
        tracing::error!(error = %e, action, "failed to write audit log");
    }
}

#[derive(Debug, serde::Serialize)]
pub struct AuditEntry {
    pub at: i64,
    pub actor: String,
    pub action: String,
    pub detail: String,
}

pub async fn audit_log(db: &Db, limit: i64) -> Result<Vec<AuditEntry>> {
    let rows =
        sqlx::query("SELECT at, actor, action, detail FROM audit_log ORDER BY id DESC LIMIT ?")
            .bind(limit)
            .fetch_all(db)
            .await?;
    rows.iter()
        .map(|r| {
            Ok(AuditEntry {
                at: r.try_get("at")?,
                actor: r.try_get("actor")?,
                action: r.try_get("action")?,
                detail: r.try_get("detail")?,
            })
        })
        .collect()
}
