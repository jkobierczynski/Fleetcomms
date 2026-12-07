//! The MLS delivery service (build step 7): key packages, one group per chat
//! room and per voice room, commits in order, welcomes.
//!
//! The server never holds a key. It decides who *should* be in a room's group
//! (whoever may read the chat or be in the voice room, with the device they
//! signed in with last) and tells members what to commit; their devices do
//! the adding and removing. A commit is taken only at the group's current
//! epoch, so concurrent committers cannot fork the group.
//!
//! A device that cannot be added (nobody in the group is connected) or has
//! lost its state starts a new generation of the group. Messages sealed under
//! an older generation stay readable for whoever kept those keys.

use crate::auth::{AuthUser, Claims};
use crate::chat::{self, Cache};
use crate::db::{self, Db, now};
use crate::error::ApiError;
use crate::plan::{self, Ctx};
use crate::voice::RoomRef;
use crate::{AppState, Audience};
use anyhow::Result;
use axum::extract::{Path, Query, State};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use fleetcomms_proto::mls::*;
use fleetcomms_proto::{ServerEvent, b64, key_fingerprint, unb64};
use serde::Deserialize;
use sqlx::Row;
use std::collections::HashSet;

type ApiResult<T> = Result<T, ApiError>;

/// Most key packages a device may keep on the server.
const MAX_KEY_PACKAGES: i64 = 50;
/// Largest key package, commit or welcome accepted.
const MAX_BLOB: usize = 512 * 1024;
/// Adds and removals in one commit, at most.
const MAX_CHANGES: usize = 50;
/// A request nobody answered for this long lets the device start over.
const REQUEST_PATIENCE_SECS: i64 = 120;
/// Commits kept per group; a device further behind rejoins.
const KEEP_COMMITS: i64 = 1000;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/mls/key-packages", get(count).post(upload))
        .route("/mls/status", post(status))
        .route("/mls/rooms/{room}/create", post(create))
        .route("/mls/rooms/{room}/request", post(request))
        .route("/mls/rooms/{room}/pending", get(pending))
        .route("/mls/rooms/{room}/commit", post(commit))
        .route("/mls/rooms/{room}/commits", get(commits))
        .route("/mls/welcomes", get(welcomes))
        .route("/mls/welcomes/{id}", delete(drop_welcome))
}

// --- who and where -------------------------------------------------------------------

/// The calling device.
struct Me {
    user: db::User,
    identity: String,
    public_key: Vec<u8>,
}

/// The identity of the device a user signed in with last.
pub fn identity_of(user: &db::User) -> Option<String> {
    user.device_public_key
        .as_deref()
        .map(|k| device_identity(&user.id, &key_fingerprint(k)))
}

async fn me(s: &AppState, c: &Claims) -> ApiResult<Me> {
    let user = db::get_user(&s.db, &c.sub)
        .await?
        .filter(|u| !u.disabled)
        .ok_or(ApiError::Unauthorized)?;
    let public_key = user
        .device_public_key
        .clone()
        .ok_or_else(|| ApiError::BadRequest("no device key: sign in again".into()))?;
    let identity = device_identity(&user.id, &key_fingerprint(&public_key));
    Ok(Me {
        user,
        identity,
        public_key,
    })
}

/// May this user's device be in the room's group: read the chat, or be in
/// the voice room?
pub async fn may_hold(db: &Db, room: &str, user: &db::User) -> Result<bool> {
    if user.disabled {
        return Ok(false);
    }
    if let Some(r) = RoomRef::parse(room) {
        let Some(channel) = plan::channel_of_room(db, &r).await? else {
            return Ok(false);
        };
        let Some(ctx) = Ctx::load(db, &channel, &user.id).await? else {
            return Ok(false);
        };
        return Ok(ctx.room_access(&r).is_some());
    }
    let Some(row) = chat::get_room(db, room).await? else {
        return Ok(false);
    };
    Ok(chat::seat(db, &mut Cache::default(), user, &row)
        .await?
        .access
        .read)
}

async fn check_room(s: &AppState, room: &str, me: &Me) -> ApiResult<()> {
    if !may_hold(&s.db, room, &me.user).await? {
        // Same answer as a room that does not exist, so ids cannot be probed.
        return Err(ApiError::NotFound("no such room".into()));
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct GroupRow {
    pub group_id: String,
    pub generation: u64,
    pub epoch: u64,
}

pub async fn group_of(db: &Db, room: &str) -> Result<Option<GroupRow>> {
    let row = sqlx::query("SELECT group_id, generation, epoch FROM mls_groups WHERE room = ?")
        .bind(room)
        .fetch_optional(db)
        .await?;
    Ok(row.map(|r| GroupRow {
        group_id: r.get("group_id"),
        generation: r.get::<i64, _>("generation") as u64,
        epoch: r.get::<i64, _>("epoch") as u64,
    }))
}

/// (identity, user id) of every device in a group.
async fn members(db: &Db, group: &str) -> Result<Vec<(String, String)>> {
    let rows = sqlx::query("SELECT identity, user_id FROM mls_members WHERE group_id = ?")
        .bind(group)
        .fetch_all(db)
        .await?;
    Ok(rows
        .iter()
        .map(|r| (r.get("identity"), r.get("user_id")))
        .collect())
}

struct Member {
    identity: String,
    user_id: String,
    /// The member's leaf in the group's tree.
    leaf: Option<u32>,
}

async fn members_with_leaves(db: &Db, group: &str) -> Result<Vec<Member>> {
    let rows = sqlx::query("SELECT identity, user_id, leaf FROM mls_members WHERE group_id = ?")
        .bind(group)
        .fetch_all(db)
        .await?;
    Ok(rows
        .iter()
        .map(|r| Member {
            identity: r.get("identity"),
            user_id: r.get("user_id"),
            leaf: r.get::<Option<i64>, _>("leaf").map(|l| l as u32),
        })
        .collect())
}

pub(crate) async fn is_member(db: &Db, group: &str, identity: &str) -> Result<bool> {
    Ok(
        sqlx::query("SELECT 1 FROM mls_members WHERE group_id = ? AND identity = ?")
            .bind(group)
            .bind(identity)
            .fetch_optional(db)
            .await?
            .is_some(),
    )
}

async fn member_group(s: &AppState, room: &str, me: &Me) -> ApiResult<GroupRow> {
    check_room(s, room, me).await?;
    let g = group_of(&s.db, room)
        .await?
        .ok_or_else(|| ApiError::Conflict("the room has no group yet".into()))?;
    if !is_member(&s.db, &g.group_id, &me.identity).await? {
        return Err(ApiError::Forbidden(
            "this device is not in the group".into(),
        ));
    }
    Ok(g)
}

/// Tell these users' devices to sync the room.
fn tell(s: &AppState, room: &str, users: impl IntoIterator<Item = String>) {
    let users: Vec<String> = users
        .into_iter()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    if !users.is_empty() {
        s.send(
            Audience::Users(users),
            ServerEvent::Mls {
                room: room.to_string(),
            },
        );
    }
}

async fn requesters(db: &Db, room: &str) -> Result<Vec<String>> {
    Ok(
        sqlx::query_scalar("SELECT user_id FROM mls_requests WHERE room = ?")
            .bind(room)
            .fetch_all(db)
            .await?,
    )
}

fn decode(what: &str, text: &str) -> ApiResult<Vec<u8>> {
    let bytes = unb64(text).map_err(|_| ApiError::BadRequest(format!("{what} is not base64")))?;
    if bytes.is_empty() || bytes.len() > MAX_BLOB {
        return Err(ApiError::BadRequest(format!("{what} has a bad size")));
    }
    Ok(bytes)
}

// --- key packages --------------------------------------------------------------------

async fn available(db: &Db, identity: &str) -> Result<u32> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM mls_key_packages WHERE identity = ? AND reserved_room IS NULL",
    )
    .bind(identity)
    .fetch_one(db)
    .await?;
    Ok(n as u32)
}

async fn count(
    State(s): State<AppState>,
    AuthUser(c): AuthUser,
) -> ApiResult<Json<KeyPackageCount>> {
    let me = me(&s, &c).await?;
    Ok(Json(KeyPackageCount {
        available: available(&s.db, &me.identity).await?,
    }))
}

async fn upload(
    State(s): State<AppState>,
    AuthUser(c): AuthUser,
    Json(req): Json<KeyPackageUpload>,
) -> ApiResult<Json<KeyPackageCount>> {
    let me = me(&s, &c).await?;
    // Packages of an older device key can never be used again.
    sqlx::query("DELETE FROM mls_key_packages WHERE user_id = ? AND identity <> ?")
        .bind(&me.user.id)
        .bind(&me.identity)
        .execute(&s.db)
        .await?;
    let stored: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM mls_key_packages WHERE identity = ?")
            .bind(&me.identity)
            .fetch_one(&s.db)
            .await?;
    if stored + req.key_packages.len() as i64 > MAX_KEY_PACKAGES {
        return Err(ApiError::BadRequest(format!(
            "at most {MAX_KEY_PACKAGES} key packages per device"
        )));
    }
    let mut blobs = Vec::new();
    for kp in &req.key_packages {
        let bytes = decode("a key package", kp)?;
        fleetcomms_mls::check_key_package(&bytes, &me.identity, &me.public_key)
            .map_err(|e| ApiError::BadRequest(e.to_string()))?;
        blobs.push(bytes);
    }
    let t = now();
    for bytes in blobs {
        sqlx::query(
            "INSERT INTO mls_key_packages (user_id, identity, data, created_at) VALUES (?, ?, ?, ?)",
        )
        .bind(&me.user.id)
        .bind(&me.identity)
        .bind(bytes)
        .bind(t)
        .execute(&s.db)
        .await?;
    }
    // Someone may have been waiting for these to be added somewhere.
    let rooms: Vec<String> = sqlx::query_scalar("SELECT room FROM mls_requests WHERE identity = ?")
        .bind(&me.identity)
        .fetch_all(&s.db)
        .await?;
    for room in rooms {
        if let Some(g) = group_of(&s.db, &room).await? {
            let users = members(&s.db, &g.group_id).await?.into_iter().map(|m| m.1);
            tell(&s, &room, users);
        }
    }
    Ok(Json(KeyPackageCount {
        available: available(&s.db, &me.identity).await?,
    }))
}

// --- rooms ---------------------------------------------------------------------------

/// Is anyone else in the group connected (with a client that runs MLS)?
fn others_online(s: &AppState, members: &[(String, String)], me: &str) -> bool {
    members
        .iter()
        .any(|(_, user)| user != me && s.mls_online(user))
}

async fn state(s: &AppState, room: &str, me: &Me) -> Result<MlsRoomState> {
    let g = group_of(&s.db, room).await?;
    let Some(g) = g else {
        let retired: Option<i64> =
            sqlx::query_scalar("SELECT generation FROM mls_retired WHERE room = ?")
                .bind(room)
                .fetch_optional(&s.db)
                .await?;
        return Ok(MlsRoomState {
            room: room.to_string(),
            group: None,
            epoch: 0,
            member: false,
            may_reset: true,
            next_group: group_name(room, retired.map_or(0, |g| g as u64 + 1)),
        });
    };
    let all = members(&s.db, &g.group_id).await?;
    let member = all.iter().any(|(i, _)| *i == me.identity);
    let waited: Option<i64> =
        sqlx::query_scalar("SELECT at FROM mls_requests WHERE room = ? AND identity = ?")
            .bind(room)
            .bind(&me.identity)
            .fetch_optional(&s.db)
            .await?;
    let may_reset = !others_online(s, &all, &me.user.id)
        || waited.is_some_and(|at| now() - at > REQUEST_PATIENCE_SECS);
    Ok(MlsRoomState {
        room: room.to_string(),
        group: Some(g.group_id),
        epoch: g.epoch,
        member,
        may_reset,
        next_group: group_name(room, g.generation + 1),
    })
}

async fn status(
    State(s): State<AppState>,
    AuthUser(c): AuthUser,
    Json(req): Json<MlsStatusRequest>,
) -> ApiResult<Json<Vec<MlsRoomState>>> {
    let me = me(&s, &c).await?;
    if req.rooms.len() > 500 {
        return Err(ApiError::BadRequest("too many rooms".into()));
    }
    chat::sync_rooms(&s.db).await?;
    let mut out = Vec::new();
    for room in req.rooms {
        // Rooms the device may not be in are left out.
        if may_hold(&s.db, &room, &me.user).await? {
            out.push(state(&s, &room, &me).await?);
        }
    }
    Ok(Json(out))
}

/// Start the room's group (or a new generation of it) with only this device.
async fn create(
    State(s): State<AppState>,
    AuthUser(c): AuthUser,
    Path(room): Path<String>,
    Json(req): Json<MlsCreateRequest>,
) -> ApiResult<Json<MlsRoomState>> {
    let me = me(&s, &c).await?;
    chat::sync_rooms(&s.db).await?;
    check_room(&s, &room, &me).await?;
    let st = state(&s, &room, &me).await?;
    if req.group != st.next_group {
        return Err(ApiError::Conflict(format!(
            "the next group of this room is {}",
            st.next_group
        )));
    }
    if !st.may_reset {
        return Err(ApiError::Conflict(
            "the group is in use: ask to be added instead".into(),
        ));
    }
    let (_, generation) = parse_group(&req.group).expect("named by the server");
    let old = match &st.group {
        Some(g) => members(&s.db, g).await?,
        None => Vec::new(),
    };
    let mut tx = s.db.begin().await?;
    // The old generation's members, commits and welcomes go with it.
    let gone = sqlx::query("DELETE FROM mls_groups WHERE room = ? AND group_id IS ?")
        .bind(&room)
        .bind(&st.group)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if st.group.is_some() && gone != 1 {
        return Err(ApiError::Conflict("the group changed: try again".into()));
    }
    sqlx::query(
        "INSERT INTO mls_groups (room, group_id, generation, epoch, created_at) VALUES (?, ?, ?, 0, ?)",
    )
    .bind(&room)
    .bind(&req.group)
    .bind(generation as i64)
    .bind(now())
    .execute(&mut *tx)
    .await
    .map_err(|_| ApiError::Conflict("someone else started the group: try again".into()))?;
    // The device that starts the group holds leaf 0.
    sqlx::query("INSERT INTO mls_members (group_id, identity, user_id, leaf) VALUES (?, ?, ?, 0)")
        .bind(&req.group)
        .bind(&me.identity)
        .bind(&me.user.id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM mls_requests WHERE room = ? AND identity = ?")
        .bind(&room)
        .bind(&me.identity)
        .execute(&mut *tx)
        .await?;
    // Key packages set aside for the old group are free again.
    sqlx::query("UPDATE mls_key_packages SET reserved_room = NULL WHERE reserved_room = ?")
        .bind(&room)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    tracing::info!(room, group = req.group, by = me.identity, "new MLS group");
    // Everyone of the old generation asks to be added to the new one.
    let mut users: Vec<String> = old.into_iter().map(|m| m.1).collect();
    users.extend(requesters(&s.db, &room).await?);
    users.retain(|u| *u != me.user.id);
    tell(&s, &room, users);
    Ok(Json(state(&s, &room, &me).await?))
}

#[derive(Deserialize)]
struct RequestQuery {
    #[serde(default)]
    rejoin: bool,
}

/// Ask to be added to the room's group (`rejoin`: this device is in it but
/// lost its state, so take it out and add it again).
async fn request(
    State(s): State<AppState>,
    AuthUser(c): AuthUser,
    Path(room): Path<String>,
    Query(q): Query<RequestQuery>,
) -> ApiResult<Json<MlsRoomState>> {
    let me = me(&s, &c).await?;
    chat::sync_rooms(&s.db).await?;
    check_room(&s, &room, &me).await?;
    let g = group_of(&s.db, &room)
        .await?
        .ok_or_else(|| ApiError::Conflict("the room has no group yet".into()))?;
    sqlx::query(
        "INSERT INTO mls_requests (room, identity, user_id, rejoin, at) VALUES (?, ?, ?, ?, ?)
         ON CONFLICT (room, identity) DO UPDATE SET rejoin = excluded.rejoin",
    )
    .bind(&room)
    .bind(&me.identity)
    .bind(&me.user.id)
    .bind(q.rejoin)
    .bind(now())
    .execute(&s.db)
    .await?;
    let users = members(&s.db, &g.group_id).await?.into_iter().map(|m| m.1);
    tell(&s, &room, users);
    Ok(Json(state(&s, &room, &me).await?))
}

/// What a member should commit now: devices to add (with a key package set
/// aside for this room) and devices to take out.
async fn pending(
    State(s): State<AppState>,
    AuthUser(c): AuthUser,
    Path(room): Path<String>,
) -> ApiResult<Json<MlsPending>> {
    let me = me(&s, &c).await?;
    let g = member_group(&s, &room, &me).await?;
    let mut out = MlsPending {
        group: g.group_id.clone(),
        epoch: g.epoch,
        ..Default::default()
    };
    let requests = sqlx::query("SELECT identity, user_id, rejoin FROM mls_requests WHERE room = ?")
        .bind(&room)
        .fetch_all(&s.db)
        .await?;
    let rejoining: HashSet<String> = requests
        .iter()
        .filter(|r| r.get::<bool, _>("rejoin"))
        .map(|r| r.get("identity"))
        .collect();
    let all = members(&s.db, &g.group_id).await?;
    for (identity, user_id) in &all {
        if *identity == me.identity || out.removes.len() >= MAX_CHANGES {
            continue;
        }
        let keep = match db::get_user(&s.db, user_id).await? {
            Some(u) => {
                identity_of(&u).as_deref() == Some(identity)
                    && may_hold(&s.db, &room, &u).await?
                    && !rejoining.contains(identity)
            }
            None => false,
        };
        if !keep {
            out.removes.push(identity.clone());
        }
    }
    let in_group: HashSet<&str> = all.iter().map(|(i, _)| i.as_str()).collect();
    for r in &requests {
        if out.adds.len() >= MAX_CHANGES {
            break;
        }
        let identity: String = r.get("identity");
        let user_id: String = r.get("user_id");
        let wanted = match db::get_user(&s.db, &user_id).await? {
            Some(u) => {
                identity_of(&u).as_deref() == Some(identity.as_str())
                    && may_hold(&s.db, &room, &u).await?
            }
            None => false,
        };
        let done = in_group.contains(identity.as_str()) && !rejoining.contains(&identity);
        if !wanted || done {
            sqlx::query("DELETE FROM mls_requests WHERE room = ? AND identity = ?")
                .bind(&room)
                .bind(&identity)
                .execute(&s.db)
                .await?;
            continue;
        }
        // A rejoining member that is still in may only be re-added along with
        // its removal (its own device cannot remove itself).
        if identity == me.identity {
            continue;
        }
        if let Some((id, data)) = reserve(&s.db, &room, &identity).await? {
            out.adds.push(MlsAdd {
                identity,
                key_package_id: id,
                key_package: b64(&data),
            });
        }
    }
    Ok(Json(out))
}

/// Set aside one of the device's key packages for this room (or reuse the
/// one already set aside), so two rooms never add with the same package.
async fn reserve(db: &Db, room: &str, identity: &str) -> Result<Option<(i64, Vec<u8>)>> {
    let row = sqlx::query(
        "SELECT id, data FROM mls_key_packages
         WHERE identity = ?1 AND (reserved_room = ?2 OR reserved_room IS NULL)
         ORDER BY reserved_room IS NULL, id LIMIT 1",
    )
    .bind(identity)
    .bind(room)
    .fetch_optional(db)
    .await?;
    let Some(row) = row else { return Ok(None) };
    let id: i64 = row.get("id");
    let taken = sqlx::query(
        "UPDATE mls_key_packages SET reserved_room = ?2
         WHERE id = ?1 AND (reserved_room IS NULL OR reserved_room = ?2)",
    )
    .bind(id)
    .bind(room)
    .execute(db)
    .await?
    .rows_affected();
    Ok((taken == 1).then(|| (id, row.get("data"))))
}

async fn commit(
    State(s): State<AppState>,
    AuthUser(c): AuthUser,
    Path(room): Path<String>,
    Json(req): Json<MlsCommitRequest>,
) -> ApiResult<Json<MlsRoomState>> {
    let me = me(&s, &c).await?;
    let g = member_group(&s, &room, &me).await?;
    if g.group_id != req.group || g.epoch != req.epoch {
        return Err(ApiError::Conflict(
            "the group moved on: catch up first".into(),
        ));
    }
    if req.adds.len() > MAX_CHANGES || req.removes.len() > MAX_CHANGES {
        return Err(ApiError::BadRequest(
            "too many changes in one commit".into(),
        ));
    }
    if req.removes.contains(&me.identity) {
        return Err(ApiError::BadRequest("a device cannot remove itself".into()));
    }
    let commit = decode("the commit", &req.commit)?;
    let welcome = match (&req.welcome, req.adds.is_empty()) {
        (Some(w), false) => Some(decode("the welcome", w)?),
        (None, true) => None,
        _ => {
            return Err(ApiError::BadRequest(
                "a welcome goes with adds, and only then".into(),
            ));
        }
    };
    // What the commit really does: the server keeps its member list from
    // that, and the request's lists must say the same.
    let did = fleetcomms_mls::read_commit(&commit, &g.group_id, g.epoch)
        .map_err(|e| ApiError::BadRequest(format!("{e:#}")))?;
    let before = members_with_leaves(&s.db, &g.group_id).await?;
    let my_leaf = before
        .iter()
        .find(|m| m.identity == me.identity)
        .and_then(|m| m.leaf);
    if my_leaf != Some(did.sender) {
        return Err(ApiError::BadRequest(
            "the commit is not signed as this device".into(),
        ));
    }
    // Removals: leaves of current members, each once, as the request says.
    let mut removed: Vec<&Member> = Vec::new();
    for leaf in &did.removes {
        let m = before
            .iter()
            .find(|m| m.leaf == Some(*leaf))
            .ok_or_else(|| ApiError::BadRequest(format!("leaf {leaf} is not in the group")))?;
        if removed.iter().any(|r| r.identity == m.identity) {
            return Err(ApiError::BadRequest("a device is removed twice".into()));
        }
        removed.push(m);
    }
    let said: HashSet<&str> = req.removes.iter().map(String::as_str).collect();
    let done: HashSet<&str> = removed.iter().map(|m| m.identity.as_str()).collect();
    if said.len() != req.removes.len() || said != done {
        return Err(ApiError::BadRequest(
            "the commit removes other devices than the request says".into(),
        ));
    }
    if done.contains(me.identity.as_str()) {
        return Err(ApiError::BadRequest("a device cannot remove itself".into()));
    }
    // Adds: key packages handed out for this room, of devices that still
    // belong, exactly those the request names.
    let mut named = Vec::new();
    for id in &req.adds {
        let row = sqlx::query(
            "SELECT identity, user_id, data FROM mls_key_packages WHERE id = ? AND reserved_room = ?",
        )
        .bind(id)
        .bind(&room)
        .fetch_optional(&s.db)
        .await?
        .ok_or_else(|| ApiError::Conflict("a key package is gone: ask what to add again".into()))?;
        let (identity, user_id, data): (String, String, Vec<u8>) =
            (row.get("identity"), row.get("user_id"), row.get("data"));
        let user = db::get_user(&s.db, &user_id).await?;
        let ok = match &user {
            Some(u) => {
                identity_of(u).as_deref() == Some(identity.as_str())
                    && may_hold(&s.db, &room, u).await?
            }
            None => false,
        };
        if !ok {
            return Err(ApiError::Conflict(
                "that device may not be added: ask again".into(),
            ));
        }
        named.push((*id, identity, user_id, data));
    }
    if named.len() != did.adds.len() {
        return Err(ApiError::BadRequest(
            "the commit adds other devices than the request says".into(),
        ));
    }
    // In the commit's order, each takes the leftmost free leaf (RFC 9420:
    // removals first, then adds).
    let mut taken: HashSet<u32> = before
        .iter()
        .filter(|m| !done.contains(m.identity.as_str()))
        .filter_map(|m| m.leaf)
        .collect();
    let mut added = Vec::new();
    for kp in &did.adds {
        let i = named.iter().position(|n| n.3 == *kp).ok_or_else(|| {
            ApiError::BadRequest("the commit adds other devices than the request says".into())
        })?;
        let (id, identity, user_id, _) = named.swap_remove(i);
        if before.iter().any(|m| m.identity == identity) && !done.contains(identity.as_str()) {
            return Err(ApiError::BadRequest(format!(
                "{identity} is already in the group"
            )));
        }
        let leaf = (0..).find(|l| !taken.contains(l)).expect("a free leaf");
        taken.insert(leaf);
        added.push((id, identity, user_id, leaf, kp));
    }
    // The welcome must be for exactly the devices added.
    if let Some(w) = &welcome {
        let mut for_whom = fleetcomms_mls::welcome_members(w)
            .map_err(|e| ApiError::BadRequest(format!("the welcome: {e:#}")))?;
        let mut want = added
            .iter()
            .map(|a| fleetcomms_mls::key_package_ref(a.4))
            .collect::<anyhow::Result<Vec<_>>>()
            .map_err(|e| ApiError::BadRequest(format!("{e:#}")))?;
        for_whom.sort();
        want.sort();
        if for_whom != want {
            return Err(ApiError::BadRequest(
                "the welcome is not for the devices added".into(),
            ));
        }
    }

    let mut tx = s.db.begin().await?;
    let moved =
        sqlx::query("UPDATE mls_groups SET epoch = epoch + 1 WHERE group_id = ? AND epoch = ?")
            .bind(&g.group_id)
            .bind(g.epoch as i64)
            .execute(&mut *tx)
            .await?
            .rows_affected();
    if moved != 1 {
        return Err(ApiError::Conflict(
            "the group moved on: catch up first".into(),
        ));
    }
    let t = now();
    sqlx::query("INSERT INTO mls_commits (group_id, epoch, data, at) VALUES (?, ?, ?, ?)")
        .bind(&g.group_id)
        .bind(g.epoch as i64)
        .bind(&commit)
        .bind(t)
        .execute(&mut *tx)
        .await?;
    for r in &req.removes {
        sqlx::query("DELETE FROM mls_members WHERE group_id = ? AND identity = ?")
            .bind(&g.group_id)
            .bind(r)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM mls_welcomes WHERE group_id = ? AND identity = ?")
            .bind(&g.group_id)
            .bind(r)
            .execute(&mut *tx)
            .await?;
    }
    for (id, identity, user_id, leaf, _) in &added {
        sqlx::query(
            "INSERT INTO mls_members (group_id, identity, user_id, leaf) VALUES (?, ?, ?, ?)",
        )
        .bind(&g.group_id)
        .bind(identity)
        .bind(user_id)
        .bind(*leaf as i64)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM mls_key_packages WHERE id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM mls_requests WHERE room = ? AND identity = ?")
            .bind(&room)
            .bind(identity)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO mls_welcomes (group_id, identity, epoch, data) VALUES (?, ?, ?, ?)",
        )
        .bind(&g.group_id)
        .bind(identity)
        .bind(g.epoch as i64 + 1)
        .bind(welcome.as_ref().expect("checked above"))
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query("DELETE FROM mls_commits WHERE group_id = ? AND epoch < ?")
        .bind(&g.group_id)
        .bind(g.epoch as i64 - KEEP_COMMITS)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    let mut users: Vec<String> = before.into_iter().map(|m| m.user_id).collect();
    users.extend(added.into_iter().map(|a| a.2));
    users.retain(|u| *u != me.user.id);
    tell(&s, &room, users);
    Ok(Json(state(&s, &room, &me).await?))
}

#[derive(Deserialize)]
struct CommitsQuery {
    group: String,
    since: u64,
}

async fn commits(
    State(s): State<AppState>,
    AuthUser(c): AuthUser,
    Path(room): Path<String>,
    Query(q): Query<CommitsQuery>,
) -> ApiResult<Json<Vec<MlsCommitEntry>>> {
    let me = me(&s, &c).await?;
    let g = member_group(&s, &room, &me).await?;
    if g.group_id != q.group {
        return Err(ApiError::Conflict("the room has a new group".into()));
    }
    let rows = sqlx::query(
        "SELECT epoch, data FROM mls_commits WHERE group_id = ? AND epoch >= ? ORDER BY epoch",
    )
    .bind(&g.group_id)
    .bind(q.since as i64)
    .fetch_all(&s.db)
    .await?;
    let out: Vec<MlsCommitEntry> = rows
        .iter()
        .map(|r| MlsCommitEntry {
            epoch: r.get::<i64, _>("epoch") as u64,
            commit: b64(&r.get::<Vec<u8>, _>("data")),
        })
        .collect();
    let first = out.first().map_or(g.epoch, |e| e.epoch);
    if q.since < g.epoch && first != q.since {
        return Err(ApiError::Conflict(
            "too far behind: rejoin the group".into(),
        ));
    }
    Ok(Json(out))
}

async fn welcomes(
    State(s): State<AppState>,
    AuthUser(c): AuthUser,
) -> ApiResult<Json<Vec<MlsWelcome>>> {
    let me = me(&s, &c).await?;
    let rows = sqlx::query(
        "SELECT w.id, g.room, w.group_id, w.epoch, w.data FROM mls_welcomes w
         JOIN mls_groups g ON g.group_id = w.group_id
         WHERE w.identity = ? ORDER BY w.id",
    )
    .bind(&me.identity)
    .fetch_all(&s.db)
    .await?;
    Ok(Json(
        rows.iter()
            .map(|r| MlsWelcome {
                id: r.get("id"),
                room: r.get("room"),
                group: r.get("group_id"),
                epoch: r.get::<i64, _>("epoch") as u64,
                welcome: b64(&r.get::<Vec<u8>, _>("data")),
            })
            .collect(),
    ))
}

async fn drop_welcome(
    State(s): State<AppState>,
    AuthUser(c): AuthUser,
    Path(id): Path<i64>,
) -> ApiResult<()> {
    let me = me(&s, &c).await?;
    sqlx::query("DELETE FROM mls_welcomes WHERE id = ? AND identity = ?")
        .bind(id)
        .bind(&me.identity)
        .execute(&s.db)
        .await?;
    Ok(())
}

/// Drop the groups of rooms that no longer exist (dissolved voice groups,
/// deleted channels).
pub async fn prune(db: &Db) -> Result<()> {
    let rooms: Vec<String> = sqlx::query_scalar("SELECT room FROM mls_groups")
        .fetch_all(db)
        .await?;
    for room in rooms {
        let exists = match RoomRef::parse(&room) {
            Some(r) => {
                plan::channel_of_room(db, &r).await?.is_some()
                    && match &r {
                        RoomRef::Broadcast(ch) => db::get_channel(db, ch).await?.is_some(),
                        RoomRef::Group(_) => true,
                    }
            }
            None => chat::get_room(db, &room).await?.is_some(),
        };
        if !exists {
            sqlx::query("DELETE FROM mls_groups WHERE room = ?")
                .bind(&room)
                .execute(db)
                .await?;
            sqlx::query("DELETE FROM mls_requests WHERE room = ?")
                .bind(&room)
                .execute(db)
                .await?;
        }
    }
    Ok(())
}
