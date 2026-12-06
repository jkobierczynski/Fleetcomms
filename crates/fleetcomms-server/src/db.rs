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

/// A strictly increasing timestamp (milliseconds) for ordering membership
/// observations. Take it before asking Discord: a check that started later saw
/// state at least as fresh, and no two observations ever tie.
pub fn stamp() -> i64 {
    use std::sync::atomic::{AtomicI64, Ordering};
    static LAST: AtomicI64 = AtomicI64::new(0);
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let mut last = LAST.load(Ordering::Relaxed);
    loop {
        let next = now_ms.max(last + 1);
        match LAST.compare_exchange_weak(last, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return next,
            Err(actual) => last = actual,
        }
    }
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
    pub disabled_at: Option<i64>,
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
        disabled_at: r.try_get("disabled_at")?,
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

/// Create or refresh a Discord-backed user after a successful membership check
/// that started at `checked_at`.
///
/// Returns `None` when the check is stale: access was removed after it started,
/// so it must not re-enable the account. A fresh check after a real rejoin does
/// re-enable it, and then ends every session from before the removal.
pub async fn upsert_discord_user(
    db: &Db,
    discord_id: &str,
    display_name: &str,
    role: AppRole,
    checked_at: i64,
) -> Result<Option<User>> {
    let id = format!("discord:{discord_id}");
    let mut tx = db.begin().await?;
    let existing = sqlx::query("SELECT * FROM users WHERE id = ?")
        .bind(&id)
        .fetch_optional(&mut *tx)
        .await?;
    match existing.as_ref().map(row_to_user).transpose()? {
        None => {
            sqlx::query(
                "INSERT INTO users (id, discord_id, display_name, role, role_checked_at, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )
            .bind(&id)
            .bind(discord_id)
            .bind(display_name)
            .bind(role.as_str())
            .bind(checked_at)
            .bind(now())
            .execute(&mut *tx)
            .await?;
        }
        Some(u) => {
            // A check that started before the latest removal is stale, even if a
            // fresher check has re-enabled the account since.
            if u.disabled_at.is_some_and(|removed| removed >= checked_at) {
                return Ok(None);
            }
            if u.disabled {
                // Rejoined after a removal: nothing from before may come back.
                sqlx::query("UPDATE sessions SET revoked = 1 WHERE user_id = ?")
                    .bind(&id)
                    .execute(&mut *tx)
                    .await?;
            }
            // Never let an older observation overwrite a newer role.
            sqlx::query(
                "UPDATE users SET display_name = ?2, disabled = 0,
                     role = CASE WHEN role_checked_at < ?4 THEN ?3 ELSE role END,
                     role_checked_at = MAX(role_checked_at, ?4)
                 WHERE id = ?1",
            )
            .bind(&id)
            .bind(display_name)
            .bind(role.as_str())
            .bind(checked_at)
            .execute(&mut *tx)
            .await?;
        }
    }
    let row = sqlx::query("SELECT * FROM users WHERE id = ?")
        .bind(&id)
        .fetch_one(&mut *tx)
        .await?;
    let user = row_to_user(&row)?;
    tx.commit().await?;
    Ok(Some(user))
}

pub async fn create_local_user_tx(
    tx: &mut sqlx::SqliteConnection,
    display_name: &str,
    role: AppRole,
    device_key: &[u8],
) -> Result<String> {
    let id = format!("local:{}", uuid::Uuid::new_v4());
    let t = now();
    sqlx::query(
        "INSERT INTO users (id, display_name, role, role_checked_at, device_public_key, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )
    .bind(&id)
    .bind(display_name)
    .bind(role.as_str())
    .bind(stamp())
    .bind(device_key)
    .bind(t)
    .execute(&mut *tx)
    .await?;
    Ok(id)
}

/// What applying a role observed in Discord did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoleChange {
    /// A newer observation was already stored; nothing changed.
    Stale,
    Unchanged,
    Promoted {
        from: AppRole,
    },
    /// Sessions other than `keep_session` were ended in the same transaction.
    Demoted {
        from: AppRole,
    },
}

/// Store a role observed in Discord at `checked_at`. On a demotion, end the
/// user's sessions (except `keep_session`) in the same transaction, so no token
/// carrying the old role can be refreshed.
pub async fn apply_role(
    db: &Db,
    id: &str,
    role: AppRole,
    display_name: Option<&str>,
    checked_at: i64,
    keep_session: Option<&str>,
) -> Result<RoleChange> {
    let mut tx = db.begin().await?;
    let row = sqlx::query("SELECT role, role_checked_at FROM users WHERE id = ?")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(row) = row else {
        return Ok(RoleChange::Stale);
    };
    let current: AppRole = row
        .try_get::<String, _>("role")?
        .parse()
        .map_err(anyhow::Error::msg)?;
    let last_checked: i64 = row.try_get("role_checked_at")?;
    if last_checked >= checked_at {
        return Ok(RoleChange::Stale);
    }
    sqlx::query(
        "UPDATE users SET role = ?2, role_checked_at = ?3, display_name = COALESCE(?4, display_name) WHERE id = ?1",
    )
    .bind(id)
    .bind(role.as_str())
    .bind(checked_at)
    .bind(display_name)
    .execute(&mut *tx)
    .await?;
    let change = if role < current {
        sqlx::query("UPDATE sessions SET revoked = 1 WHERE user_id = ?1 AND id IS NOT ?2")
            .bind(id)
            .bind(keep_session)
            .execute(&mut *tx)
            .await?;
        RoleChange::Demoted { from: current }
    } else if role > current {
        RoleChange::Promoted { from: current }
    } else {
        RoleChange::Unchanged
    };
    tx.commit().await?;
    Ok(change)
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
    sqlx::query("UPDATE users SET disabled = 1, disabled_at = ?2 WHERE id = ?1")
        .bind(id)
        .bind(stamp())
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE sessions SET revoked = 1 WHERE user_id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

/// Every enabled Discord-backed account (for reconciling after a gateway reconnect).
pub async fn enabled_discord_ids(db: &Db) -> Result<Vec<String>> {
    let rows =
        sqlx::query("SELECT discord_id FROM users WHERE discord_id IS NOT NULL AND disabled = 0")
            .fetch_all(db)
            .await?;
    rows.iter().map(|r| Ok(r.try_get("discord_id")?)).collect()
}

// --- sessions ---------------------------------------------------------------

/// Create a session for an enabled user; returns (session id, refresh token),
/// or `None` if the user is disabled at the moment of insertion.
pub async fn create_session(
    db: &Db,
    user_id: &str,
    ttl_days: u64,
) -> Result<Option<(String, String)>> {
    let mut conn = db.acquire().await?;
    create_session_tx(&mut conn, user_id, ttl_days).await
}

pub async fn create_session_tx(
    conn: &mut sqlx::SqliteConnection,
    user_id: &str,
    ttl_days: u64,
) -> Result<Option<(String, String)>> {
    let id = uuid::Uuid::new_v4().to_string();
    let refresh = random_secret();
    let t = now();
    let res = sqlx::query(
        "INSERT INTO sessions (id, user_id, refresh_hash, expires_at, created_at)
         SELECT ?1, ?2, ?3, ?4, ?5 WHERE EXISTS (SELECT 1 FROM users WHERE id = ?2 AND disabled = 0)",
    )
    .bind(&id)
    .bind(user_id)
    .bind(hash(&refresh))
    .bind(t + (ttl_days as i64) * 86_400)
    .bind(t)
    .execute(&mut *conn)
    .await?;
    Ok((res.rows_affected() == 1).then_some((id, refresh)))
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

/// The account's current role if the session is active, else `None`.
pub async fn active_session_role(db: &Db, session_id: &str) -> Result<Option<AppRole>> {
    let row = sqlx::query(
        "SELECT u.role FROM sessions s JOIN users u ON u.id = s.user_id
         WHERE s.id = ? AND s.revoked = 0 AND s.expires_at > ? AND u.disabled = 0",
    )
    .bind(session_id)
    .bind(now())
    .fetch_optional(db)
    .await?;
    match row {
        Some(r) => Ok(Some(
            r.try_get::<String, _>("role")?
                .parse()
                .map_err(anyhow::Error::msg)?,
        )),
        None => Ok(None),
    }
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

/// Redeem an invite, create the local account and its first session in one
/// transaction. Returns `None` if the code is unknown, expired or already used;
/// the conditional update keeps two concurrent redemptions from both succeeding.
pub async fn redeem_invite(
    db: &Db,
    code: &str,
    display_name: &str,
    device_key: &[u8],
    ttl_days: u64,
) -> Result<Option<(User, String, String)>> {
    let t = now();
    let mut tx = db.begin().await?;
    let row = sqlx::query(
        "UPDATE invites SET redeemed_by = ?2, redeemed_at = ?3
         WHERE code_hash = ?1 AND redeemed_by IS NULL AND expires_at > ?3
         RETURNING role",
    )
    .bind(hash(&normalize_invite(code)))
    .bind(display_name)
    .bind(t)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else { return Ok(None) };
    let role: AppRole = row
        .try_get::<String, _>("role")?
        .parse()
        .map_err(anyhow::Error::msg)?;
    let user_id = create_local_user_tx(&mut tx, display_name, role, device_key).await?;
    let (sid, refresh) = create_session_tx(&mut tx, &user_id, ttl_days)
        .await?
        .ok_or_else(|| anyhow::anyhow!("new account is disabled"))?;
    sqlx::query("UPDATE invites SET redeemed_by = ?2 WHERE code_hash = ?1")
        .bind(hash(&normalize_invite(code)))
        .bind(&user_id)
        .execute(&mut *tx)
        .await?;
    let user = row_to_user(
        &sqlx::query("SELECT * FROM users WHERE id = ?")
            .bind(&user_id)
            .fetch_one(&mut *tx)
            .await?,
    )?;
    tx.commit().await?;
    Ok(Some((user, sid, refresh)))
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

/// Create a channel and its groups together: all or nothing.
pub async fn create_channel_with_groups(db: &Db, name: &str, groups: &[String]) -> Result<Channel> {
    let mut tx = db.begin().await?;
    let id = format!("ch_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
    let t = now();
    sqlx::query("INSERT INTO channels (id, name, created_at) VALUES (?, ?, ?)")
        .bind(&id)
        .bind(name)
        .bind(t)
        .execute(&mut *tx)
        .await?;
    let mut out = Vec::new();
    for g in groups {
        let gid = format!("gr_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
        sqlx::query("INSERT INTO groups (id, channel_id, name, guests_may_talk, created_at) VALUES (?, ?, ?, 0, ?)")
            .bind(&gid)
            .bind(&id)
            .bind(g)
            .bind(t)
            .execute(&mut *tx)
            .await?;
        out.push(Group {
            id: gid,
            name: g.clone(),
            guests_may_talk: false,
        });
    }
    tx.commit().await?;
    Ok(Channel {
        id,
        name: name.to_string(),
        groups: out,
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
