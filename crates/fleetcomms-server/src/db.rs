//! SQLite storage. Secrets (refresh tokens, login codes, invite codes) are
//! stored only as SHA-256 hashes.

use anyhow::Result;
use fleetcomms_proto::{
    AppRole, Channel, Group, GroupKind, Member, Template, TemplateGroup, UpdateGroupRequest,
    UserSummary, key_fingerprint,
};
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

const GROUP_COLS: &str = "id, channel_id, name, guests_may_talk, kind, locked, monitor_allowed";

fn row_to_group(g: &sqlx::sqlite::SqliteRow) -> Result<Group> {
    let kind: String = g.try_get("kind")?;
    Ok(Group {
        id: g.try_get("id")?,
        name: g.try_get("name")?,
        guests_may_talk: g.try_get::<i64, _>("guests_may_talk")? != 0,
        kind: match kind.as_str() {
            "command" => GroupKind::Command,
            _ => GroupKind::Squad,
        },
        locked: g.try_get::<i64, _>("locked")? != 0,
        monitor_allowed: g.try_get::<i64, _>("monitor_allowed")? != 0,
    })
}

fn kind_str(kind: GroupKind) -> &'static str {
    match kind {
        GroupKind::Squad => "squad",
        GroupKind::Command => "command",
    }
}

fn new_group_id() -> String {
    format!("gr_{}", &uuid::Uuid::new_v4().simple().to_string()[..12])
}

/// Whether a database error is a UNIQUE constraint (duplicate name, second command net).
pub fn is_unique_violation(e: &anyhow::Error) -> bool {
    e.downcast_ref::<sqlx::Error>()
        .and_then(|e| e.as_database_error())
        .is_some_and(|e| e.is_unique_violation())
}

pub async fn list_channels(db: &Db) -> Result<Vec<Channel>> {
    let chans = sqlx::query("SELECT id, name, voice_activation FROM channels ORDER BY created_at")
        .fetch_all(db)
        .await?;
    let groups = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {GROUP_COLS} FROM groups ORDER BY kind = 'squad', created_at, name"
    )))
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
            gs.push(row_to_group(g)?);
        }
        out.push(Channel {
            id: cid,
            name: c.try_get("name")?,
            groups: gs,
            voice_activation: c.try_get::<i64, _>("voice_activation")? != 0,
        });
    }
    Ok(out)
}

pub async fn get_channel(db: &Db, channel_id: &str) -> Result<Option<Channel>> {
    let Some(c) = sqlx::query("SELECT id, name, voice_activation FROM channels WHERE id = ?")
        .bind(channel_id)
        .fetch_optional(db)
        .await?
    else {
        return Ok(None);
    };
    let groups = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {GROUP_COLS} FROM groups WHERE channel_id = ? ORDER BY kind = 'squad', created_at, name"
    )))
    .bind(channel_id)
    .fetch_all(db)
    .await?;
    Ok(Some(Channel {
        id: c.try_get("id")?,
        name: c.try_get("name")?,
        groups: groups.iter().map(row_to_group).collect::<Result<_>>()?,
        voice_activation: c.try_get::<i64, _>("voice_activation")? != 0,
    }))
}

pub async fn create_channel(db: &Db, name: &str) -> Result<Channel> {
    create_channel_with_groups(db, name, &[]).await
}

/// Create a channel and its groups together: all or nothing.
pub async fn create_channel_with_groups(
    db: &Db,
    name: &str,
    groups: &[TemplateGroup],
) -> Result<Channel> {
    let mut tx = db.begin().await?;
    let id = format!("ch_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
    sqlx::query("INSERT INTO channels (id, name, created_at) VALUES (?, ?, ?)")
        .bind(&id)
        .bind(name)
        .bind(now())
        .execute(&mut *tx)
        .await?;
    let mut out = Vec::new();
    for g in groups {
        out.push(insert_group(&mut tx, &id, &g.name, false, g.kind).await?);
    }
    tx.commit().await?;
    Ok(Channel {
        id,
        name: name.to_string(),
        groups: out,
        voice_activation: false,
    })
}

async fn insert_group(
    conn: &mut sqlx::SqliteConnection,
    channel_id: &str,
    name: &str,
    guests_may_talk: bool,
    kind: GroupKind,
) -> Result<Group> {
    let id = new_group_id();
    sqlx::query(
        "INSERT INTO groups (id, channel_id, name, guests_may_talk, kind, created_at)
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(channel_id)
    .bind(name)
    .bind(guests_may_talk as i64)
    .bind(kind_str(kind))
    .bind(now())
    .execute(&mut *conn)
    .await?;
    Ok(Group {
        id,
        name: name.to_string(),
        guests_may_talk,
        kind,
        locked: false,
        monitor_allowed: true,
    })
}

pub async fn create_group(
    db: &Db,
    channel_id: &str,
    name: &str,
    guests_may_talk: bool,
    kind: GroupKind,
) -> Result<Group> {
    let mut conn = db.acquire().await?;
    insert_group(&mut conn, channel_id, name, guests_may_talk, kind).await
}

/// Add the template's groups that the channel does not have yet (by name).
/// A command net is skipped when the channel already has one. Returns the new groups.
pub async fn apply_template(
    db: &Db,
    channel_id: &str,
    groups: &[TemplateGroup],
) -> Result<Vec<Group>> {
    let mut tx = db.begin().await?;
    let mut out = Vec::new();
    for g in groups {
        let exists = sqlx::query(
            "SELECT 1 FROM groups WHERE channel_id = ?1 AND (name = ?2 OR (?3 = 'command' AND kind = 'command'))",
        )
        .bind(channel_id)
        .bind(&g.name)
        .bind(kind_str(g.kind))
        .fetch_optional(&mut *tx)
        .await?
        .is_some();
        if !exists {
            out.push(insert_group(&mut tx, channel_id, &g.name, false, g.kind).await?);
        }
    }
    tx.commit().await?;
    Ok(out)
}

pub async fn get_group(db: &Db, group_id: &str) -> Result<Option<(Group, String)>> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {GROUP_COLS} FROM groups WHERE id = ?"
    )))
    .bind(group_id)
    .fetch_optional(db)
    .await?;
    Ok(match row {
        Some(g) => Some((row_to_group(&g)?, g.try_get("channel_id")?)),
        None => None,
    })
}

pub async fn update_group(db: &Db, group_id: &str, req: &UpdateGroupRequest) -> Result<()> {
    sqlx::query(
        "UPDATE groups SET name = COALESCE(?2, name),
             locked = COALESCE(?3, locked),
             monitor_allowed = COALESCE(?4, monitor_allowed),
             guests_may_talk = COALESCE(?5, guests_may_talk)
         WHERE id = ?1",
    )
    .bind(group_id)
    .bind(req.name.as_deref())
    .bind(req.locked.map(|b| b as i64))
    .bind(req.monitor_allowed.map(|b| b as i64))
    .bind(req.guests_may_talk.map(|b| b as i64))
    .execute(db)
    .await?;
    Ok(())
}

/// Dissolve a group; its members lose their assignment. Returns their user ids.
pub async fn delete_group(db: &Db, group_id: &str) -> Result<Vec<String>> {
    let mut tx = db.begin().await?;
    let rows = sqlx::query("DELETE FROM assignments WHERE group_id = ? RETURNING user_id")
        .bind(group_id)
        .fetch_all(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM groups WHERE id = ?")
        .bind(group_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    rows.iter().map(|r| Ok(r.try_get("user_id")?)).collect()
}

pub async fn channel_exists(db: &Db, channel_id: &str) -> Result<bool> {
    Ok(sqlx::query("SELECT 1 FROM channels WHERE id = ?")
        .bind(channel_id)
        .fetch_optional(db)
        .await?
        .is_some())
}

// --- who runs a channel, who is where ------------------------------------------

pub async fn is_commander(db: &Db, channel_id: &str, user_id: &str) -> Result<bool> {
    Ok(
        sqlx::query("SELECT 1 FROM channel_commanders WHERE channel_id = ? AND user_id = ?")
            .bind(channel_id)
            .bind(user_id)
            .fetch_optional(db)
            .await?
            .is_some(),
    )
}

pub async fn set_commander(
    db: &Db,
    channel_id: &str,
    user_id: &str,
    on: bool,
    by: &str,
) -> Result<()> {
    if on {
        sqlx::query(
            "INSERT OR IGNORE INTO channel_commanders (channel_id, user_id, appointed_by, appointed_at)
             VALUES (?, ?, ?, ?)",
        )
        .bind(channel_id)
        .bind(user_id)
        .bind(by)
        .bind(now())
        .execute(db)
        .await?;
    } else {
        sqlx::query("DELETE FROM channel_commanders WHERE channel_id = ? AND user_id = ?")
            .bind(channel_id)
            .bind(user_id)
            .execute(db)
            .await?;
    }
    Ok(())
}

pub async fn commanders(db: &Db, channel_id: &str) -> Result<Vec<String>> {
    let rows = sqlx::query(
        "SELECT user_id FROM channel_commanders WHERE channel_id = ? ORDER BY appointed_at",
    )
    .bind(channel_id)
    .fetch_all(db)
    .await?;
    rows.iter().map(|r| Ok(r.try_get("user_id")?)).collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assignment {
    pub group_id: String,
    pub is_lead: bool,
    pub assigned_by: String,
    pub assigned_at: i64,
}

pub async fn assignment(db: &Db, channel_id: &str, user_id: &str) -> Result<Option<Assignment>> {
    let row = sqlx::query(
        "SELECT group_id, is_lead, assigned_by, assigned_at FROM assignments WHERE channel_id = ? AND user_id = ?",
    )
    .bind(channel_id)
    .bind(user_id)
    .fetch_optional(db)
    .await?;
    Ok(match row {
        Some(r) => Some(Assignment {
            group_id: r.try_get("group_id")?,
            is_lead: r.try_get::<i64, _>("is_lead")? != 0,
            assigned_by: r.try_get("assigned_by")?,
            assigned_at: r.try_get("assigned_at")?,
        }),
        None => None,
    })
}

/// Put a user in a group of the channel, replacing their earlier group there.
/// A move drops the lead flag. Assigning someone else lifts a kick.
/// Returns the group they were in before, if it was a different one.
pub async fn assign(
    db: &Db,
    channel_id: &str,
    user_id: &str,
    group_id: &str,
    by: &str,
) -> Result<Option<String>> {
    let mut tx = db.begin().await?;
    let before: Option<String> =
        sqlx::query("SELECT group_id FROM assignments WHERE channel_id = ? AND user_id = ?")
            .bind(channel_id)
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await?
            .map(|r| r.try_get("group_id"))
            .transpose()?;
    if before.as_deref() != Some(group_id) {
        sqlx::query(
            "INSERT INTO assignments (user_id, channel_id, group_id, is_lead, assigned_by, assigned_at)
             VALUES (?1, ?2, ?3, 0, ?4, ?5)
             ON CONFLICT (user_id, channel_id) DO UPDATE SET
                 group_id = ?3, is_lead = 0, assigned_by = ?4, assigned_at = ?5",
        )
        .bind(user_id)
        .bind(channel_id)
        .bind(group_id)
        .bind(by)
        .bind(now())
        .execute(&mut *tx)
        .await?;
    }
    if by != user_id {
        sqlx::query("UPDATE channel_flags SET kicked = 0 WHERE channel_id = ? AND user_id = ?")
            .bind(channel_id)
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(before.filter(|b| b != group_id))
}

/// Remove a user's assignment in a channel. Returns the group they were in.
pub async fn unassign(db: &Db, channel_id: &str, user_id: &str) -> Result<Option<String>> {
    let row = sqlx::query(
        "DELETE FROM assignments WHERE channel_id = ? AND user_id = ? RETURNING group_id",
    )
    .bind(channel_id)
    .bind(user_id)
    .fetch_optional(db)
    .await?;
    Ok(row.map(|r| r.try_get("group_id")).transpose()?)
}

/// Appoint or remove a group lead. Returns false if the user has no assignment.
pub async fn set_lead(db: &Db, channel_id: &str, user_id: &str, on: bool) -> Result<bool> {
    let res =
        sqlx::query("UPDATE assignments SET is_lead = ? WHERE channel_id = ? AND user_id = ?")
            .bind(on as i64)
            .bind(channel_id)
            .bind(user_id)
            .execute(db)
            .await?;
    Ok(res.rows_affected() == 1)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Flags {
    pub muted: bool,
    pub kicked: bool,
}

pub async fn flags(db: &Db, channel_id: &str, user_id: &str) -> Result<Flags> {
    let row =
        sqlx::query("SELECT muted, kicked FROM channel_flags WHERE channel_id = ? AND user_id = ?")
            .bind(channel_id)
            .bind(user_id)
            .fetch_optional(db)
            .await?;
    Ok(match row {
        Some(r) => Flags {
            muted: r.try_get::<i64, _>("muted")? != 0,
            kicked: r.try_get::<i64, _>("kicked")? != 0,
        },
        None => Flags::default(),
    })
}

pub async fn set_muted(db: &Db, channel_id: &str, user_id: &str, muted: bool) -> Result<()> {
    sqlx::query(
        "INSERT INTO channel_flags (channel_id, user_id, muted) VALUES (?1, ?2, ?3)
         ON CONFLICT (channel_id, user_id) DO UPDATE SET muted = ?3",
    )
    .bind(channel_id)
    .bind(user_id)
    .bind(muted as i64)
    .execute(db)
    .await?;
    Ok(())
}

/// Kick: drop the assignment and block self-joins. Returns the group they were in.
pub async fn kick(db: &Db, channel_id: &str, user_id: &str) -> Result<Option<String>> {
    let mut tx = db.begin().await?;
    let row = sqlx::query(
        "DELETE FROM assignments WHERE channel_id = ? AND user_id = ? RETURNING group_id",
    )
    .bind(channel_id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO channel_flags (channel_id, user_id, kicked) VALUES (?1, ?2, 1)
         ON CONFLICT (channel_id, user_id) DO UPDATE SET kicked = 1",
    )
    .bind(channel_id)
    .bind(user_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(row.map(|r| r.try_get("group_id")).transpose()?)
}

pub async fn unkick(db: &Db, channel_id: &str, user_id: &str) -> Result<()> {
    sqlx::query("UPDATE channel_flags SET kicked = 0 WHERE channel_id = ? AND user_id = ?")
        .bind(channel_id)
        .bind(user_id)
        .execute(db)
        .await?;
    Ok(())
}

pub async fn roster_members(db: &Db, channel_id: &str) -> Result<Vec<Member>> {
    let rows = sqlx::query(
        "SELECT a.user_id, u.display_name, u.role, a.group_id, a.is_lead, u.away,
                COALESCE(f.muted, 0) AS muted
         FROM assignments a JOIN users u ON u.id = a.user_id
         LEFT JOIN channel_flags f ON f.channel_id = a.channel_id AND f.user_id = a.user_id
         WHERE a.channel_id = ? AND u.disabled = 0
         ORDER BY a.is_lead DESC, u.display_name COLLATE NOCASE",
    )
    .bind(channel_id)
    .fetch_all(db)
    .await?;
    rows.iter()
        .map(|r| {
            Ok(Member {
                user_id: r.try_get("user_id")?,
                display_name: r.try_get("display_name")?,
                role: r
                    .try_get::<String, _>("role")?
                    .parse()
                    .map_err(anyhow::Error::msg)?,
                group_id: r.try_get("group_id")?,
                is_lead: r.try_get::<i64, _>("is_lead")? != 0,
                muted: r.try_get::<i64, _>("muted")? != 0,
                away: r.try_get::<i64, _>("away")? != 0,
            })
        })
        .collect()
}

pub async fn list_users(db: &Db) -> Result<Vec<UserSummary>> {
    let rows = sqlx::query(
        "SELECT id, display_name, role, away FROM users WHERE disabled = 0 ORDER BY display_name COLLATE NOCASE",
    )
    .fetch_all(db)
    .await?;
    rows.iter()
        .map(|r| {
            Ok(UserSummary {
                id: r.try_get("id")?,
                display_name: r.try_get("display_name")?,
                role: r
                    .try_get::<String, _>("role")?
                    .parse()
                    .map_err(anyhow::Error::msg)?,
                away: r.try_get::<i64, _>("away")? != 0,
            })
        })
        .collect()
}

pub async fn set_voice_activation(db: &Db, channel_id: &str, on: bool) -> Result<()> {
    sqlx::query("UPDATE channels SET voice_activation = ? WHERE id = ?")
        .bind(on as i64)
        .bind(channel_id)
        .execute(db)
        .await?;
    Ok(())
}

pub async fn set_away(db: &Db, user_id: &str, away: bool) -> Result<()> {
    sqlx::query("UPDATE users SET away = ? WHERE id = ?")
        .bind(away as i64)
        .bind(user_id)
        .execute(db)
        .await?;
    Ok(())
}

// --- templates ------------------------------------------------------------------

pub async fn list_templates(db: &Db) -> Result<Vec<Template>> {
    let rows = sqlx::query("SELECT id, name, groups FROM templates ORDER BY name COLLATE NOCASE")
        .fetch_all(db)
        .await?;
    rows.iter().map(row_to_template).collect()
}

fn row_to_template(r: &sqlx::sqlite::SqliteRow) -> Result<Template> {
    Ok(Template {
        id: r.try_get("id")?,
        name: r.try_get("name")?,
        groups: serde_json::from_str(&r.try_get::<String, _>("groups")?)?,
    })
}

pub async fn get_template(db: &Db, id: &str) -> Result<Option<Template>> {
    let row = sqlx::query("SELECT id, name, groups FROM templates WHERE id = ?")
        .bind(id)
        .fetch_optional(db)
        .await?;
    row.as_ref().map(row_to_template).transpose()
}

/// Save a template, replacing one with the same name.
pub async fn save_template(
    db: &Db,
    name: &str,
    groups: &[TemplateGroup],
    by: &str,
) -> Result<Template> {
    let id = format!("tp_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
    let row = sqlx::query(
        "INSERT INTO templates (id, name, groups, created_by, created_at) VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (name) DO UPDATE SET groups = ?3, created_by = ?4, created_at = ?5
         RETURNING id, name, groups",
    )
    .bind(&id)
    .bind(name)
    .bind(serde_json::to_string(groups)?)
    .bind(by)
    .bind(now())
    .fetch_one(db)
    .await?;
    row_to_template(&row)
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
