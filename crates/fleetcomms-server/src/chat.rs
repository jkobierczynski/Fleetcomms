//! Chat groups: rooms, messages and their admin tools.
//!
//! Rooms for the org, every channel, command net and voice group follow the
//! voice structure: their ids derive from it, they are created on demand, and
//! a group's chat goes when the group is dissolved. Who may read, post and
//! administer comes from `fleetcomms_proto::chat_access`; this module works
//! out the facts it needs from the database.
//!
//! Admins of a chat can let only themselves write in it, allow pictures for
//! members (admins may always post them), cap picture size, and clear its
//! messages or just its pictures. Pictures live in the database next to
//! their message and go with it.
//!
//! Once a room has an MLS group (see `crate::mls`), messages, captions and
//! pictures arrive sealed with the group's key and are stored as they came;
//! the server cannot read them, and takes nothing unsealed in that room.

use crate::auth::AuthUser;
use crate::db::{self, Db, now};
use crate::error::ApiError;
use crate::plan::Ctx;
use crate::{AppState, Audience};
use anyhow::Result;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::header;
use axum::response::IntoResponse;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use fleetcomms_proto::*;
use serde::Deserialize;
use sqlx::Row;
use std::collections::HashMap;

type ApiResult<T> = Result<T, ApiError>;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/chat/rooms", get(list_rooms))
        .route("/chat/rooms/{id}", axum::routing::patch(update_room))
        .route("/chat/rooms/{id}/messages", get(history).post(post_message))
        .route(
            "/chat/rooms/{id}/pictures",
            post(post_picture).layer(DefaultBodyLimit::max(MAX_PICTURE_KB as usize * 1024)),
        )
        .route("/chat/rooms/{id}/clear", post(clear))
        .route("/chat/pictures/{id}", get(get_picture))
        .route("/chat/rooms/{id}/mute", post(mute))
        .route("/chat/rooms/{id}/members", post(member))
        .route("/chat/messages/{id}", delete(delete_message))
        .route("/chat/messages/{id}/pin", post(pin))
        .route("/chat/adhoc", post(create_adhoc))
        .route("/chat/direct", post(open_direct))
}

// --- rooms in the database ----------------------------------------------------------

#[derive(Debug, Clone)]
pub struct RoomRow {
    pub id: String,
    pub kind: ChatKind,
    pub r#ref: String,
    pub name: String,
    pub created_by: String,
    pub slow_mode_secs: u32,
    pub retention_days: Option<u32>,
    pub archived: bool,
    pub members_may_post: bool,
    pub members_may_post_pictures: bool,
    pub max_picture_kb: u32,
}

fn parse_kind(s: &str) -> Result<ChatKind> {
    Ok(match s {
        "announcements" => ChatKind::Announcements,
        "org" => ChatKind::Org,
        "channel" => ChatKind::Channel,
        "command" => ChatKind::Command,
        "group" => ChatKind::Group,
        "adhoc" => ChatKind::Adhoc,
        "direct" => ChatKind::Direct,
        other => anyhow::bail!("unknown chat kind {other}"),
    })
}

fn row_to_room(r: &sqlx::sqlite::SqliteRow) -> Result<RoomRow> {
    Ok(RoomRow {
        id: r.try_get("id")?,
        kind: parse_kind(&r.try_get::<String, _>("kind")?)?,
        r#ref: r.try_get("ref")?,
        name: r.try_get("name")?,
        created_by: r.try_get("created_by")?,
        slow_mode_secs: r.try_get::<i64, _>("slow_mode_secs")? as u32,
        retention_days: r
            .try_get::<Option<i64>, _>("retention_days")?
            .map(|d| d as u32),
        archived: r.try_get::<i64, _>("archived")? != 0,
        members_may_post: r.try_get::<i64, _>("members_may_post")? != 0,
        members_may_post_pictures: r.try_get::<i64, _>("members_may_post_pictures")? != 0,
        max_picture_kb: r.try_get::<i64, _>("max_picture_kb")? as u32,
    })
}

/// Create the rooms the voice structure implies and drop the chats of
/// dissolved groups (their messages go with them).
pub async fn sync_rooms(db: &Db) -> Result<()> {
    let t = now();
    let mut tx = db.begin().await?;
    sqlx::query(
        "INSERT OR IGNORE INTO chat_rooms (id, kind, ref, created_at) VALUES
             ('announcements', 'announcements', '', ?1), ('org', 'org', '', ?1)",
    )
    .bind(t)
    .execute(&mut *tx)
    .await?;
    for (prefix, kind) in [("c_", "channel"), ("k_", "command")] {
        sqlx::query(
            "INSERT OR IGNORE INTO chat_rooms (id, kind, ref, created_at)
             SELECT ?1 || id, ?2, id, ?3 FROM channels",
        )
        .bind(prefix)
        .bind(kind)
        .bind(t)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query(
        "INSERT OR IGNORE INTO chat_rooms (id, kind, ref, created_at)
         SELECT 'g_' || id, 'group', id, ?1 FROM groups",
    )
    .bind(t)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "DELETE FROM chat_rooms WHERE kind = 'group' AND ref NOT IN (SELECT id FROM groups)",
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

pub async fn get_room(db: &Db, id: &str) -> Result<Option<RoomRow>> {
    let row = sqlx::query("SELECT * FROM chat_rooms WHERE id = ?")
        .bind(id)
        .fetch_optional(db)
        .await?;
    row.as_ref().map(row_to_room).transpose()
}

async fn all_rooms(db: &Db) -> Result<Vec<RoomRow>> {
    let rows = sqlx::query("SELECT * FROM chat_rooms ORDER BY created_at, id")
        .fetch_all(db)
        .await?;
    rows.iter().map(row_to_room).collect()
}

/// (joined_at, created_by) of a member of an ad-hoc or direct room.
async fn membership(db: &Db, room: &str, user: &str) -> Result<Option<i64>> {
    Ok(
        sqlx::query("SELECT joined_at FROM chat_members WHERE room_id = ? AND user_id = ?")
            .bind(room)
            .bind(user)
            .fetch_optional(db)
            .await?
            .map(|r| r.get::<i64, _>("joined_at")),
    )
}

// --- who may do what -------------------------------------------------------------------

/// Someone's access to one room, and from when they may read its history.
#[derive(Debug, Clone, Copy, Default)]
pub struct Seat {
    pub access: ChatAccess,
    /// History starts here (unix seconds) for people who joined a group later.
    pub since: Option<i64>,
}

/// Channel contexts loaded once per request.
#[derive(Default)]
pub struct Cache {
    ctx: HashMap<String, Option<Ctx>>,
    group_channel: HashMap<String, Option<String>>,
}

impl Cache {
    async fn ctx(&mut self, db: &Db, channel: &str, user: &str) -> Result<Option<&Ctx>> {
        if !self.ctx.contains_key(channel) {
            let c = Ctx::load(db, channel, user).await?;
            self.ctx.insert(channel.to_string(), c);
        }
        Ok(self.ctx[channel].as_ref())
    }

    async fn channel_of_group(&mut self, db: &Db, group: &str) -> Result<Option<String>> {
        if !self.group_channel.contains_key(group) {
            let ch = db::get_group(db, group).await?.map(|(_, ch)| ch);
            self.group_channel.insert(group.to_string(), ch);
        }
        Ok(self.group_channel[group].clone())
    }
}

pub async fn seat(db: &Db, cache: &mut Cache, user: &db::User, room: &RoomRow) -> Result<Seat> {
    if user.disabled {
        return Ok(Seat::default());
    }
    let mut who = ChatStanding {
        role: Some(user.role),
        ..Default::default()
    };
    let mut since = None;
    // Someone kicked from a channel is out of its chats too.
    let fill = |who: &mut ChatStanding, ctx: &Ctx| {
        let kicked = ctx.flags.kicked && !ctx.runs;
        who.in_channel = ctx.present() && !kicked;
        who.runs_channel = ctx.runs;
        who.lead_in_channel = who.in_channel && ctx.standing().is_lead;
    };
    match room.kind {
        ChatKind::Announcements | ChatKind::Org => {}
        ChatKind::Channel | ChatKind::Command => {
            if let Some(ctx) = cache.ctx(db, &room.r#ref, &user.id).await? {
                fill(&mut who, ctx);
            }
        }
        ChatKind::Group => {
            if let Some(ch) = cache.channel_of_group(db, &room.r#ref).await?
                && let Some(ctx) = cache.ctx(db, &ch, &user.id).await?
            {
                fill(&mut who, ctx);
                if who.in_channel
                    && let Some(a) = &ctx.assignment
                    && a.group_id == room.r#ref
                {
                    who.in_group = true;
                    who.leads_group = ctx.standing().is_lead;
                    if !ctx.runs {
                        since = Some(a.assigned_at);
                    }
                }
            }
        }
        ChatKind::Adhoc | ChatKind::Direct => {
            if let Some(joined) = membership(db, &room.id, &user.id).await? {
                who.member = true;
                if room.kind == ChatKind::Adhoc {
                    since = Some(joined);
                }
            }
            who.creator = room.created_by == user.id;
        }
    }
    let mut access = chat_access(room.kind, who);
    if !room.members_may_post && !access.admin {
        access.post = false;
    }
    if room.archived {
        access.post = false;
    }
    access.pictures = access.post && (access.pictures || room.members_may_post_pictures);
    if access.admin {
        since = None;
    }
    Ok(Seat { access, since })
}

/// Can this user read this room? Used to filter live messages per socket.
pub async fn can_read(db: &Db, user_id: &str, room_id: &str) -> bool {
    let (Ok(Some(user)), Ok(Some(room))) =
        (db::get_user(db, user_id).await, get_room(db, room_id).await)
    else {
        return false;
    };
    matches!(seat(db, &mut Cache::default(), &user, &room).await, Ok(s) if s.access.read)
}

async fn caller(s: &AppState, c: &crate::auth::Claims) -> ApiResult<db::User> {
    db::get_user(&s.db, &c.sub)
        .await?
        .filter(|u| !u.disabled)
        .ok_or(ApiError::Unauthorized)
}

async fn room_and_seat(s: &AppState, user: &db::User, id: &str) -> ApiResult<(RoomRow, Seat)> {
    sync_rooms(&s.db).await?;
    let room = get_room(&s.db, id)
        .await?
        .ok_or_else(|| ApiError::NotFound("no such chat room".into()))?;
    let seat = seat(&s.db, &mut Cache::default(), user, &room).await?;
    if !seat.access.read {
        // Same answer as a missing room, so ids cannot be probed.
        return Err(ApiError::NotFound("no such chat room".into()));
    }
    Ok((room, seat))
}

// --- naming ------------------------------------------------------------------------

async fn room_name(
    db: &Db,
    room: &RoomRow,
    me: &str,
    chans: &[Channel],
) -> Result<(String, Option<String>)> {
    Ok(match room.kind {
        ChatKind::Announcements => ("Announcements".into(), None),
        ChatKind::Org => ("Org chat".into(), None),
        ChatKind::Channel | ChatKind::Command => {
            let ch = chans.iter().find(|c| c.id == room.r#ref);
            let name = ch.map(|c| c.name.as_str()).unwrap_or("?");
            let name = if room.kind == ChatKind::Command {
                format!("{name} command")
            } else {
                name.to_string()
            };
            (name, Some(room.r#ref.clone()))
        }
        ChatKind::Group => {
            let found = chans
                .iter()
                .find_map(|c| c.groups.iter().find(|g| g.id == room.r#ref).map(|g| (c, g)));
            match found {
                Some((c, g)) => (format!("{} / {}", c.name, g.name), Some(c.id.clone())),
                None => ("?".into(), None),
            }
        }
        ChatKind::Adhoc => (room.name.clone(), None),
        ChatKind::Direct => {
            let other = room.r#ref.split('|').find(|u| *u != me).unwrap_or(me);
            let name = db::get_user(db, other)
                .await?
                .map(|u| u.display_name)
                .unwrap_or_else(|| other.to_string());
            (name, None)
        }
    })
}

fn to_api(
    room: RoomRow,
    seat: Seat,
    name: String,
    channel_id: Option<String>,
    last: Option<i64>,
) -> ChatRoom {
    ChatRoom {
        id: room.id,
        kind: room.kind,
        name,
        channel_id,
        access: seat.access,
        slow_mode_secs: room.slow_mode_secs,
        retention_days: room.retention_days,
        archived: room.archived,
        last_message_id: last,
        members_may_post: room.members_may_post,
        members_may_post_pictures: room.members_may_post_pictures,
        max_picture_kb: room.max_picture_kb,
    }
}

// --- handlers -----------------------------------------------------------------------

async fn list_rooms(
    State(s): State<AppState>,
    AuthUser(c): AuthUser,
) -> ApiResult<Json<Vec<ChatRoom>>> {
    let me = caller(&s, &c).await?;
    sync_rooms(&s.db).await?;
    let chans = db::list_channels(&s.db).await?;
    let last: HashMap<String, i64> =
        sqlx::query("SELECT room_id, MAX(id) AS last FROM chat_messages GROUP BY room_id")
            .fetch_all(&s.db)
            .await
            .map_err(anyhow::Error::from)?
            .iter()
            .map(|r| (r.get("room_id"), r.get("last")))
            .collect();
    let mut cache = Cache::default();
    let mut out = Vec::new();
    for room in all_rooms(&s.db).await? {
        let seat = seat(&s.db, &mut cache, &me, &room).await?;
        if !seat.access.read {
            continue;
        }
        let (name, channel_id) = room_name(&s.db, &room, &me.id, &chans).await?;
        let last = last.get(&room.id).copied();
        out.push(to_api(room, seat, name, channel_id, last));
    }
    out.sort_by(|a, b| (a.kind, &a.name).cmp(&(b.kind, &b.name)));
    Ok(Json(out))
}

fn row_to_message(r: &sqlx::sqlite::SqliteRow) -> Result<ChatMessage> {
    Ok(ChatMessage {
        id: r.try_get("id")?,
        room_id: r.try_get("room_id")?,
        author_id: r.try_get("author_id")?,
        author_name: r.try_get("author_name")?,
        body: r.try_get("body")?,
        at: r.try_get("at")?,
        pinned: r.try_get::<i64, _>("pinned")? != 0,
        picture: r
            .try_get::<Option<String>, _>("pmime")?
            .map(|mime| -> Result<ChatPicture> {
                Ok(ChatPicture {
                    mime,
                    bytes: r.try_get::<i64, _>("psize")? as u32,
                })
            })
            .transpose()?,
        sealed: r
            .try_get::<Option<String>, _>("mls_group")?
            .map(|group| -> Result<fleetcomms_proto::mls::Sealed> {
                Ok(fleetcomms_proto::mls::Sealed {
                    group,
                    epoch: r.try_get::<i64, _>("mls_epoch")? as u64,
                })
            })
            .transpose()?,
    })
}

/// A room with an encryption group takes only messages sealed with its
/// current group (at an epoch it has reached); a room without one takes
/// only plain text.
/// A new message must be sealed with the group's current key, by a device
/// that is in the group now: old keys only open old messages.
async fn check_sealed(
    s: &AppState,
    room: &str,
    sealed: Option<&fleetcomms_proto::mls::Sealed>,
    me: &db::User,
) -> ApiResult<()> {
    let group = crate::mls::group_of(&s.db, room).await?;
    if let (Some(g), Some(x)) = (&group, sealed)
        && x.group == g.group_id
        && x.epoch == g.epoch
    {
        let in_group = match crate::mls::identity_of(me) {
            Some(id) => crate::mls::is_member(&s.db, &g.group_id, &id).await?,
            None => false,
        };
        if !in_group {
            return Err(ApiError::Forbidden(
                "this device is not in the chat's encryption group".into(),
            ));
        }
    }
    match (group, sealed) {
        (None, None) => Ok(()),
        (Some(_), None) => Err(ApiError::BadRequest(
            "this chat is end-to-end encrypted: update Fleetcomms".into(),
        )),
        (None, Some(_)) => Err(ApiError::Conflict(
            "this chat has no encryption group yet".into(),
        )),
        (Some(g), Some(x)) if x.group == g.group_id && x.epoch == g.epoch => Ok(()),
        (Some(_), Some(_)) => Err(ApiError::Conflict(
            "the chat's key changed: sync and try again".into(),
        )),
    }
}

/// A sealed body or caption: base64 of at most [`MAX_SEALED_MESSAGE`].
fn check_sealed_text(what: &str, body: &str) -> ApiResult<()> {
    if body.len() > MAX_SEALED_MESSAGE || unb64(body).is_err() {
        return Err(ApiError::BadRequest(format!("{what} is not a sealed text")));
    }
    Ok(())
}

/// Columns for `row_to_message`, with `FROM MESSAGE_FROM`.
const MESSAGE_COLS: &str = "m.id, m.room_id, m.author_id, u.display_name AS author_name, m.body, \
     m.at, m.pinned, p.mime AS pmime, length(p.bytes) AS psize, m.mls_group, m.mls_epoch";
const MESSAGE_FROM: &str = "chat_messages m JOIN users u ON u.id = m.author_id \
     LEFT JOIN chat_pictures p ON p.message_id = m.id";

#[derive(Deserialize)]
struct HistoryQuery {
    /// Messages with a smaller id (older).
    before: Option<i64>,
    limit: Option<i64>,
    /// Only pinned messages.
    #[serde(default)]
    pinned: bool,
}

async fn history(
    State(s): State<AppState>,
    AuthUser(c): AuthUser,
    Path(id): Path<String>,
    Query(q): Query<HistoryQuery>,
) -> ApiResult<Json<Vec<ChatMessage>>> {
    let me = caller(&s, &c).await?;
    let (room, seat) = room_and_seat(&s, &me, &id).await?;
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {MESSAGE_COLS} FROM {MESSAGE_FROM}
         WHERE m.room_id = ?1 AND m.id < ?2 AND m.at >= ?3 AND (?4 = 0 OR m.pinned = 1)
         ORDER BY m.id DESC LIMIT ?5"
    )))
    .bind(&room.id)
    .bind(q.before.unwrap_or(i64::MAX))
    .bind(seat.since.unwrap_or(0))
    .bind(q.pinned as i64)
    .bind(q.limit.unwrap_or(50).clamp(1, 200))
    .fetch_all(&s.db)
    .await
    .map_err(anyhow::Error::from)?;
    let mut msgs = rows
        .iter()
        .map(row_to_message)
        .collect::<Result<Vec<_>>>()?;
    msgs.reverse();
    Ok(Json(msgs))
}

/// Whether `me` may post in `room` now: not archived, allowed to write, not
/// muted, not held back by slow mode. Returns the time to stamp the message.
async fn check_post(s: &AppState, room: &RoomRow, seat: &Seat, me: &db::User) -> ApiResult<i64> {
    if room.archived {
        return Err(ApiError::Forbidden("this chat is archived".into()));
    }
    if !seat.access.post {
        return Err(ApiError::Forbidden(if room.members_may_post {
            "you can read this chat but not post in it".into()
        } else {
            "only the chat's admins write in this chat".into()
        }));
    }
    let t = now();
    if !seat.access.admin {
        let muted_until: Option<i64> = sqlx::query(
            "SELECT until FROM chat_mutes WHERE room_id = ? AND user_id = ? AND until > ?",
        )
        .bind(&room.id)
        .bind(&me.id)
        .bind(t)
        .fetch_optional(&s.db)
        .await
        .map_err(anyhow::Error::from)?
        .map(|r| r.get("until"));
        if let Some(until) = muted_until {
            return Err(ApiError::Forbidden(format!(
                "you are muted in this chat for {} more minutes",
                (until - t + 59) / 60
            )));
        }
        if room.slow_mode_secs > 0 {
            let last: Option<i64> = sqlx::query(
                "SELECT MAX(at) AS at FROM chat_messages WHERE room_id = ? AND author_id = ?",
            )
            .bind(&room.id)
            .bind(&me.id)
            .fetch_one(&s.db)
            .await
            .map_err(anyhow::Error::from)?
            .get("at");
            if let Some(last) = last {
                let wait = last + room.slow_mode_secs as i64 - t;
                if wait > 0 {
                    return Err(ApiError::Conflict(format!(
                        "slow mode: wait {wait} more seconds"
                    )));
                }
            }
        }
    }
    Ok(t)
}

async fn post_message(
    State(s): State<AppState>,
    AuthUser(c): AuthUser,
    Path(id): Path<String>,
    Json(req): Json<PostMessageRequest>,
) -> ApiResult<Json<ChatMessage>> {
    let me = caller(&s, &c).await?;
    let (room, seat) = room_and_seat(&s, &me, &id).await?;
    let t = check_post(&s, &room, &seat, &me).await?;
    check_sealed(&s, &room.id, req.sealed.as_ref(), &me).await?;
    let body = if req.sealed.is_some() {
        check_sealed_text("the message", &req.body)?;
        req.body.as_str()
    } else {
        req.body.trim()
    };
    if body.is_empty() || (req.sealed.is_none() && body.chars().count() > MAX_CHAT_MESSAGE) {
        return Err(ApiError::BadRequest(format!(
            "a message is 1 to {MAX_CHAT_MESSAGE} characters"
        )));
    }
    let msg_id: i64 = sqlx::query(
        "INSERT INTO chat_messages (room_id, author_id, body, at, mls_group, mls_epoch)
         VALUES (?, ?, ?, ?, ?, ?) RETURNING id",
    )
    .bind(&room.id)
    .bind(&me.id)
    .bind(body)
    .bind(t)
    .bind(req.sealed.as_ref().map(|x| x.group.clone()))
    .bind(req.sealed.as_ref().map(|x| x.epoch as i64))
    .fetch_one(&s.db)
    .await
    .map_err(anyhow::Error::from)?
    .get("id");
    let message = ChatMessage {
        id: msg_id,
        room_id: room.id.clone(),
        author_id: me.id.clone(),
        author_name: me.display_name.clone(),
        body: body.to_string(),
        at: t,
        pinned: false,
        picture: None,
        sealed: req.sealed,
    };
    s.send(
        Audience::Room(room.id.clone()),
        ServerEvent::Chat {
            message: message.clone(),
        },
    );
    Ok(Json(message))
}

#[derive(Deserialize)]
struct PictureQuery {
    #[serde(default)]
    caption: String,
    /// Sealed pictures: the key (`group`, `epoch`) and the picture's type,
    /// which the server cannot see in the sealed bytes.
    group: Option<String>,
    epoch: Option<u64>,
    mime: Option<String>,
}

/// `POST /chat/rooms/{id}/pictures?caption=...` with the picture as the body.
async fn post_picture(
    State(s): State<AppState>,
    AuthUser(c): AuthUser,
    Path(id): Path<String>,
    Query(q): Query<PictureQuery>,
    body: Bytes,
) -> ApiResult<Json<ChatMessage>> {
    let me = caller(&s, &c).await?;
    let (room, seat) = room_and_seat(&s, &me, &id).await?;
    let t = check_post(&s, &room, &seat, &me).await?;
    if !seat.access.pictures {
        return Err(ApiError::Forbidden(
            "only the chat's admins post pictures here".into(),
        ));
    }
    let sealed = match (q.group, q.epoch) {
        (Some(group), Some(epoch)) => Some(fleetcomms_proto::mls::Sealed { group, epoch }),
        (None, None) => None,
        _ => {
            return Err(ApiError::BadRequest(
                "a sealed picture names group and epoch".into(),
            ));
        }
    };
    check_sealed(&s, &room.id, sealed.as_ref(), &me).await?;
    // Sealing adds a nonce and a tag.
    let overhead = if sealed.is_some() { 28 } else { 0 };
    let limit = room.max_picture_kb.clamp(1, MAX_PICTURE_KB) as usize * 1024 + overhead;
    if body.is_empty() {
        return Err(ApiError::BadRequest("the picture is empty".into()));
    }
    if body.len() > limit {
        return Err(ApiError::BadRequest(format!(
            "the picture is {} KB; this chat takes up to {} KB",
            body.len().div_ceil(1024),
            room.max_picture_kb
        )));
    }
    let mime = match (&sealed, q.mime.as_deref()) {
        (Some(_), Some(m)) => PICTURE_TYPES.iter().copied().find(|t| *t == m),
        (Some(_), None) => None,
        (None, _) => sniff_picture(&body),
    };
    let Some(mime) = mime else {
        return Err(ApiError::BadRequest(
            "only PNG, JPEG, GIF and WebP pictures".into(),
        ));
    };
    let caption = if sealed.is_some() {
        if !q.caption.is_empty() {
            check_sealed_text("the caption", &q.caption)?;
        }
        q.caption.as_str()
    } else {
        q.caption.trim()
    };
    if sealed.is_none() && caption.chars().count() > MAX_CHAT_MESSAGE {
        return Err(ApiError::BadRequest(format!(
            "a caption is at most {MAX_CHAT_MESSAGE} characters"
        )));
    }
    let mut tx = s.db.begin().await.map_err(anyhow::Error::from)?;
    let msg_id: i64 = sqlx::query(
        "INSERT INTO chat_messages (room_id, author_id, body, at, mls_group, mls_epoch)
         VALUES (?, ?, ?, ?, ?, ?) RETURNING id",
    )
    .bind(&room.id)
    .bind(&me.id)
    .bind(caption)
    .bind(t)
    .bind(sealed.as_ref().map(|x| x.group.clone()))
    .bind(sealed.as_ref().map(|x| x.epoch as i64))
    .fetch_one(&mut *tx)
    .await
    .map_err(anyhow::Error::from)?
    .get("id");
    sqlx::query("INSERT INTO chat_pictures (message_id, mime, bytes) VALUES (?, ?, ?)")
        .bind(msg_id)
        .bind(mime)
        .bind(body.as_ref())
        .execute(&mut *tx)
        .await
        .map_err(anyhow::Error::from)?;
    tx.commit().await.map_err(anyhow::Error::from)?;
    let message = ChatMessage {
        id: msg_id,
        room_id: room.id.clone(),
        author_id: me.id.clone(),
        author_name: me.display_name.clone(),
        body: caption.to_string(),
        at: t,
        pinned: false,
        picture: Some(ChatPicture {
            mime: mime.into(),
            bytes: body.len() as u32,
        }),
        sealed,
    };
    s.send(
        Audience::Room(room.id.clone()),
        ServerEvent::Chat {
            message: message.clone(),
        },
    );
    Ok(Json(message))
}

/// `GET /chat/pictures/{message id}`: the picture, for people who can read
/// the message.
async fn get_picture(
    State(s): State<AppState>,
    AuthUser(c): AuthUser,
    Path(id): Path<i64>,
) -> ApiResult<axum::response::Response> {
    let me = caller(&s, &c).await?;
    let row = sqlx::query(
        "SELECT m.room_id, m.at, m.mls_group, m.mls_epoch, p.mime, p.bytes FROM chat_pictures p
         JOIN chat_messages m ON m.id = p.message_id WHERE p.message_id = ?",
    )
    .bind(id)
    .fetch_optional(&s.db)
    .await
    .map_err(anyhow::Error::from)?
    .ok_or_else(|| ApiError::NotFound("no such picture".into()))?;
    let room_id: String = row.get("room_id");
    let at: i64 = row.get("at");
    let (_, seat) = room_and_seat(&s, &me, &room_id).await?;
    if seat.since.is_some_and(|since| at < since) {
        return Err(ApiError::NotFound("no such picture".into()));
    }
    // A sealed picture is opaque bytes until the client opens it; the
    // headers say which key opens it.
    let group: Option<String> = row.get("mls_group");
    let mime: String = match group {
        Some(_) => "application/octet-stream".into(),
        None => row.get("mime"),
    };
    let bytes: Vec<u8> = row.get("bytes");
    let mut sealed = header::HeaderMap::new();
    if let Some(g) = group {
        let epoch: i64 = row.get("mls_epoch");
        for (name, value) in [
            ("x-fleetcomms-room", room_id.clone()),
            ("x-fleetcomms-group", g),
            ("x-fleetcomms-epoch", epoch.to_string()),
        ] {
            if let Ok(v) = header::HeaderValue::from_str(&value) {
                sealed.insert(name, v);
            }
        }
    }
    Ok((
        sealed,
        [
            (header::CONTENT_TYPE, mime),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".into()),
            (header::CACHE_CONTROL, "private, max-age=86400".into()),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; sandbox".into(),
            ),
        ],
        bytes,
    )
        .into_response())
}

/// `POST /chat/rooms/{id}/clear`: delete all messages, or only the pictures.
async fn clear(
    State(s): State<AppState>,
    AuthUser(c): AuthUser,
    Path(id): Path<String>,
    Json(req): Json<ClearChatRequest>,
) -> ApiResult<Json<u64>> {
    let me = caller(&s, &c).await?;
    let (room, seat) = room_and_seat(&s, &me, &id).await?;
    if !seat.access.admin {
        return Err(ApiError::Forbidden(
            "only the chat's admins clear it".into(),
        ));
    }
    let sql = if req.pictures_only {
        "DELETE FROM chat_messages WHERE room_id = ?
         AND id IN (SELECT message_id FROM chat_pictures)"
    } else {
        "DELETE FROM chat_messages WHERE room_id = ?"
    };
    let n = sqlx::query(sql)
        .bind(&room.id)
        .execute(&s.db)
        .await
        .map_err(anyhow::Error::from)?
        .rows_affected();
    db::audit(
        &s.db,
        &me.id,
        if req.pictures_only {
            "chat_pictures_cleared"
        } else {
            "chat_cleared"
        },
        &format!("{} ({n} messages)", room.id),
    )
    .await;
    s.send(
        Audience::Room(room.id.clone()),
        ServerEvent::ChatChanged {
            room_id: room.id.clone(),
        },
    );
    Ok(Json(n))
}

async fn message_room(s: &AppState, id: i64) -> ApiResult<(String, String)> {
    let row = sqlx::query("SELECT room_id, author_id FROM chat_messages WHERE id = ?")
        .bind(id)
        .fetch_optional(&s.db)
        .await
        .map_err(anyhow::Error::from)?
        .ok_or_else(|| ApiError::NotFound("no such message".into()))?;
    Ok((row.get("room_id"), row.get("author_id")))
}

async fn delete_message(
    State(s): State<AppState>,
    AuthUser(c): AuthUser,
    Path(id): Path<i64>,
) -> ApiResult<()> {
    let me = caller(&s, &c).await?;
    let (room_id, author) = message_room(&s, id).await?;
    let (_, seat) = room_and_seat(&s, &me, &room_id).await?;
    if author != me.id && !seat.access.admin {
        return Err(ApiError::Forbidden(
            "only the author or the chat's admins delete messages".into(),
        ));
    }
    sqlx::query("DELETE FROM chat_messages WHERE id = ?")
        .bind(id)
        .execute(&s.db)
        .await
        .map_err(anyhow::Error::from)?;
    if author != me.id {
        db::audit(
            &s.db,
            &me.id,
            "chat_message_deleted",
            &format!("{id} by {author} in {room_id}"),
        )
        .await;
    }
    s.send(
        Audience::Room(room_id.clone()),
        ServerEvent::ChatChanged { room_id },
    );
    Ok(())
}

async fn pin(
    State(s): State<AppState>,
    AuthUser(c): AuthUser,
    Path(id): Path<i64>,
    Json(req): Json<PinRequest>,
) -> ApiResult<()> {
    let me = caller(&s, &c).await?;
    let (room_id, _) = message_room(&s, id).await?;
    let (_, seat) = room_and_seat(&s, &me, &room_id).await?;
    if !seat.access.admin {
        return Err(ApiError::Forbidden(
            "only the chat's admins pin messages".into(),
        ));
    }
    sqlx::query("UPDATE chat_messages SET pinned = ? WHERE id = ?")
        .bind(req.on as i64)
        .bind(id)
        .execute(&s.db)
        .await
        .map_err(anyhow::Error::from)?;
    s.send(
        Audience::Room(room_id.clone()),
        ServerEvent::ChatChanged { room_id },
    );
    Ok(())
}

async fn update_room(
    State(s): State<AppState>,
    AuthUser(c): AuthUser,
    Path(id): Path<String>,
    Json(req): Json<UpdateChatRoomRequest>,
) -> ApiResult<Json<ChatRoom>> {
    let me = caller(&s, &c).await?;
    let (room, seat) = room_and_seat(&s, &me, &id).await?;
    if !seat.access.admin {
        return Err(ApiError::Forbidden(
            "only the chat's admins change it".into(),
        ));
    }
    let name = match &req.name {
        Some(_) if room.kind != ChatKind::Adhoc => {
            return Err(ApiError::BadRequest(
                "only ad-hoc groups are renamed here; other chats follow the voice names".into(),
            ));
        }
        Some(n) => Some(check_name(n)?),
        None => None,
    };
    if req
        .max_picture_kb
        .is_some_and(|kb| kb == 0 || kb > MAX_PICTURE_KB)
    {
        return Err(ApiError::BadRequest(format!(
            "the picture limit is 1 to {MAX_PICTURE_KB} KB"
        )));
    }
    if req.slow_mode_secs.is_some_and(|s| s > 3600) {
        return Err(ApiError::BadRequest(
            "slow mode is at most 3600 seconds".into(),
        ));
    }
    // 0 days means keep forever.
    let retention = req
        .retention_days
        .map(|d| if d == 0 { None } else { Some(d as i64) });
    sqlx::query(
        "UPDATE chat_rooms SET
             slow_mode_secs = COALESCE(?2, slow_mode_secs),
             retention_days = CASE WHEN ?3 THEN ?4 ELSE retention_days END,
             archived = COALESCE(?5, archived),
             name = COALESCE(?6, name),
             members_may_post = COALESCE(?7, members_may_post),
             members_may_post_pictures = COALESCE(?8, members_may_post_pictures),
             max_picture_kb = COALESCE(?9, max_picture_kb)
         WHERE id = ?1",
    )
    .bind(&room.id)
    .bind(req.slow_mode_secs.map(|v| v as i64))
    .bind(retention.is_some())
    .bind(retention.flatten())
    .bind(req.archived.map(|b| b as i64))
    .bind(name)
    .bind(req.members_may_post.map(|b| b as i64))
    .bind(req.members_may_post_pictures.map(|b| b as i64))
    .bind(req.max_picture_kb.map(|v| v as i64))
    .execute(&s.db)
    .await
    .map_err(anyhow::Error::from)?;
    db::audit(
        &s.db,
        &me.id,
        "chat_room_updated",
        &format!(
            "{} {}",
            room.id,
            serde_json::to_string(&req).unwrap_or_default()
        ),
    )
    .await;
    s.send(Audience::All, ServerEvent::ChatRoomsChanged);
    let room = get_room(&s.db, &id)
        .await?
        .ok_or(ApiError::NotFound("no such chat room".into()))?;
    let seat = seat_for(&s, &me, &room).await?;
    let chans = db::list_channels(&s.db).await?;
    let (name, channel_id) = room_name(&s.db, &room, &me.id, &chans).await?;
    Ok(Json(to_api(room, seat, name, channel_id, None)))
}

async fn seat_for(s: &AppState, me: &db::User, room: &RoomRow) -> ApiResult<Seat> {
    Ok(seat(&s.db, &mut Cache::default(), me, room).await?)
}

async fn mute(
    State(s): State<AppState>,
    AuthUser(c): AuthUser,
    Path(id): Path<String>,
    Json(req): Json<ChatMuteRequest>,
) -> ApiResult<()> {
    let me = caller(&s, &c).await?;
    let (room, seat) = room_and_seat(&s, &me, &id).await?;
    if !seat.access.admin {
        return Err(ApiError::Forbidden(
            "only the chat's admins mute people".into(),
        ));
    }
    let target = db::get_user(&s.db, &req.user_id)
        .await?
        .ok_or_else(|| ApiError::NotFound("no such account".into()))?;
    if seat_for(&s, &target, &room).await?.access.admin {
        return Err(ApiError::Forbidden(
            "admins of a chat cannot be muted in it".into(),
        ));
    }
    if req.minutes == 0 {
        sqlx::query("DELETE FROM chat_mutes WHERE room_id = ? AND user_id = ?")
            .bind(&room.id)
            .bind(&target.id)
            .execute(&s.db)
            .await
            .map_err(anyhow::Error::from)?;
    } else {
        let until = now() + req.minutes.min(60 * 24 * 30) as i64 * 60;
        sqlx::query(
            "INSERT INTO chat_mutes (room_id, user_id, until) VALUES (?1, ?2, ?3)
             ON CONFLICT (room_id, user_id) DO UPDATE SET until = ?3",
        )
        .bind(&room.id)
        .bind(&target.id)
        .bind(until)
        .execute(&s.db)
        .await
        .map_err(anyhow::Error::from)?;
    }
    db::audit(
        &s.db,
        &me.id,
        if req.minutes == 0 {
            "chat_unmuted"
        } else {
            "chat_muted"
        },
        &format!("{} in {} for {} min", target.id, room.id, req.minutes),
    )
    .await;
    Ok(())
}

fn check_name(name: &str) -> ApiResult<String> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 48 {
        return Err(ApiError::BadRequest(
            "name must be 1 to 48 characters".into(),
        ));
    }
    Ok(name.to_string())
}

/// Someone who may be put in an ad-hoc group or a direct chat.
async fn chat_target(s: &AppState, id: &str) -> ApiResult<db::User> {
    match db::get_user(&s.db, id).await? {
        Some(u) if !u.disabled && u.role != AppRole::Guest => Ok(u),
        Some(u) if u.role == AppRole::Guest => Err(ApiError::BadRequest(format!(
            "{} is a guest; guests only have their op's channel chat",
            u.display_name
        ))),
        _ => Err(ApiError::NotFound(format!("no account {id}"))),
    }
}

async fn add_member(db: &Db, room: &str, user: &str, by: &str) -> Result<()> {
    sqlx::query(
        "INSERT OR IGNORE INTO chat_members (room_id, user_id, added_by, joined_at) VALUES (?, ?, ?, ?)",
    )
    .bind(room)
    .bind(user)
    .bind(by)
    .bind(now())
    .execute(db)
    .await?;
    Ok(())
}

async fn create_adhoc(
    State(s): State<AppState>,
    AuthUser(c): AuthUser,
    Json(req): Json<CreateAdhocRequest>,
) -> ApiResult<Json<String>> {
    let me = caller(&s, &c).await?;
    if me.role == AppRole::Guest {
        return Err(ApiError::Forbidden(
            "guests cannot start chat groups".into(),
        ));
    }
    let name = check_name(&req.name)?;
    if req.members.len() > 100 {
        return Err(ApiError::BadRequest("at most 100 people at once".into()));
    }
    let mut members = Vec::new();
    for id in &req.members {
        members.push(chat_target(&s, id).await?.id);
    }
    let id = format!("a_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
    sqlx::query(
        "INSERT INTO chat_rooms (id, kind, ref, name, created_by, created_at) VALUES (?1, 'adhoc', ?1, ?2, ?3, ?4)",
    )
    .bind(&id)
    .bind(&name)
    .bind(&me.id)
    .bind(now())
    .execute(&s.db)
    .await
    .map_err(anyhow::Error::from)?;
    add_member(&s.db, &id, &me.id, &me.id).await?;
    for m in &members {
        add_member(&s.db, &id, m, &me.id).await?;
    }
    db::audit(
        &s.db,
        &me.id,
        "chat_group_created",
        &format!("{name} ({id}), {} members", members.len() + 1),
    )
    .await;
    for m in members.iter().chain([&me.id]) {
        s.send(Audience::User(m.clone()), ServerEvent::ChatRoomsChanged);
    }
    Ok(Json(id))
}

/// Add or remove someone in an ad-hoc group. Members may add people; admins
/// remove them; anyone may leave.
async fn member(
    State(s): State<AppState>,
    AuthUser(c): AuthUser,
    Path(id): Path<String>,
    Json(req): Json<ChatMemberRequest>,
) -> ApiResult<()> {
    let me = caller(&s, &c).await?;
    let (room, seat) = room_and_seat(&s, &me, &id).await?;
    if room.kind != ChatKind::Adhoc {
        return Err(ApiError::BadRequest(
            "only ad-hoc groups have members to add or remove; the others follow voice".into(),
        ));
    }
    if req.on {
        if !seat.access.post {
            return Err(ApiError::Forbidden("only members add people".into()));
        }
        let target = chat_target(&s, &req.user_id).await?;
        add_member(&s.db, &room.id, &target.id, &me.id).await?;
    } else {
        if req.user_id != me.id && !seat.access.admin {
            return Err(ApiError::Forbidden(
                "only the group's creator or an Org admin removes people".into(),
            ));
        }
        sqlx::query("DELETE FROM chat_members WHERE room_id = ? AND user_id = ?")
            .bind(&room.id)
            .bind(&req.user_id)
            .execute(&s.db)
            .await
            .map_err(anyhow::Error::from)?;
    }
    db::audit(
        &s.db,
        &me.id,
        if req.on {
            "chat_member_added"
        } else {
            "chat_member_removed"
        },
        &format!("{} in {}", req.user_id, room.id),
    )
    .await;
    s.send(
        Audience::User(req.user_id.clone()),
        ServerEvent::ChatRoomsChanged,
    );
    s.send(
        Audience::Room(room.id.clone()),
        ServerEvent::ChatChanged { room_id: room.id },
    );
    Ok(())
}

async fn open_direct(
    State(s): State<AppState>,
    AuthUser(c): AuthUser,
    Json(req): Json<DirectRequest>,
) -> ApiResult<Json<String>> {
    let me = caller(&s, &c).await?;
    if me.role == AppRole::Guest {
        return Err(ApiError::Forbidden(
            "guests cannot send direct messages".into(),
        ));
    }
    let other = chat_target(&s, &req.user_id).await?;
    if other.id == me.id {
        return Err(ApiError::BadRequest("that is you".into()));
    }
    let mut pair = [me.id.clone(), other.id.clone()];
    pair.sort();
    let r#ref = pair.join("|");
    let id = format!("d_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
    sqlx::query(
        "INSERT OR IGNORE INTO chat_rooms (id, kind, ref, created_by, created_at) VALUES (?, 'direct', ?, ?, ?)",
    )
    .bind(&id)
    .bind(&r#ref)
    .bind(&me.id)
    .bind(now())
    .execute(&s.db)
    .await
    .map_err(anyhow::Error::from)?;
    let id: String = sqlx::query("SELECT id FROM chat_rooms WHERE kind = 'direct' AND ref = ?")
        .bind(&r#ref)
        .fetch_one(&s.db)
        .await
        .map_err(anyhow::Error::from)?
        .get("id");
    for u in &pair {
        add_member(&s.db, &id, u, &me.id).await?;
    }
    s.send(
        Audience::User(other.id.clone()),
        ServerEvent::ChatRoomsChanged,
    );
    Ok(Json(id))
}

/// Delete messages past their room's retention. Runs hourly.
pub async fn apply_retention(db: &Db) -> Result<u64> {
    let res = sqlx::query(
        "DELETE FROM chat_messages WHERE EXISTS (
             SELECT 1 FROM chat_rooms r
             WHERE r.id = chat_messages.room_id AND r.retention_days IS NOT NULL
               AND chat_messages.at < ?1 - r.retention_days * 86400)",
    )
    .bind(now())
    .execute(db)
    .await?;
    Ok(res.rows_affected())
}
