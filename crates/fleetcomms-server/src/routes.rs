//! HTTP API of the org server.

use crate::auth::{AuthUser, verify_device_proof};
use crate::discord::Membership;
use crate::error::ApiError;
use crate::{AppState, db, voice};
use axum::extract::{Path, Query, State};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use fleetcomms_proto::*;
use serde::Deserialize;

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/auth/discord/start", get(discord_start))
        .route("/auth/discord/callback", get(discord_callback))
        .route("/auth/exchange", post(exchange))
        .route("/auth/refresh", post(refresh))
        .route("/auth/logout", post(logout))
        .route("/auth/invite", post(redeem_invite))
        .route("/me", get(me))
        .route("/channels", get(list_channels).post(create_channel))
        .route("/channels/{id}/groups", post(create_group))
        .route("/voice/token", post(voice_token))
        .route("/invites", post(create_invite))
        .route("/admin/audit", get(audit_log))
        .route("/livekit/webhook", post(livekit_webhook))
        .with_state(state)
}

type ApiResult<T> = Result<T, ApiError>;

// --- Discord login -------------------------------------------------------------

#[derive(Deserialize)]
struct StartQuery {
    /// Port of the client's temporary 127.0.0.1 listener.
    port: u16,
    /// Opaque value the client checks when the browser comes back.
    state: String,
}

async fn discord_start(
    State(s): State<AppState>,
    Query(q): Query<StartQuery>,
) -> ApiResult<Redirect> {
    if q.port < 1024 {
        return Err(ApiError::BadRequest("port must be 1024 or higher".into()));
    }
    if q.state.is_empty() || q.state.len() > 128 {
        return Err(ApiError::BadRequest("invalid state".into()));
    }
    let server_state = db::random_secret();
    db::put_oauth_state(&s.db, &server_state, q.port, &q.state).await?;
    Ok(Redirect::to(&s.discord.authorize_url(&server_state)))
}

#[derive(Deserialize)]
struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn page(title: &str, body: &str) -> Response {
    let (title, body) = (escape(title), escape(body));
    let html = format!(
        "<!doctype html><meta charset=utf-8><title>Fleetcomms</title>\
         <body style=\"font-family:system-ui;background:#0b1220;color:#dbe4f0;padding:3rem\">\
         <h1>{title}</h1><p>{body}</p></body>"
    );
    Html(html).into_response()
}

async fn discord_callback(State(s): State<AppState>, Query(q): Query<CallbackQuery>) -> Response {
    match discord_callback_inner(&s, q).await {
        Ok(r) => r,
        Err(e) => {
            // Details stay in the server log; the browser gets a fixed message.
            tracing::warn!(error = ?e, "Discord login failed");
            page(
                "Sign-in failed",
                "Something went wrong. Close this tab and try again from the app.",
            )
        }
    }
}

async fn discord_callback_inner(s: &AppState, q: CallbackQuery) -> anyhow::Result<Response> {
    let Some(state) = q.state else {
        anyhow::bail!("missing state")
    };
    let Some((port, client_state)) = db::take_oauth_state(&s.db, &state).await? else {
        anyhow::bail!("this sign-in link has expired");
    };
    if let Some(err) = q.error {
        anyhow::bail!("Discord returned `{err}`");
    }
    let Some(code) = q.code else {
        anyhow::bail!("missing code")
    };

    let user_token = s.discord.exchange_code(&code).await?;
    // Taken before asking Discord, so a removal that lands after this moment wins.
    let checked_at = db::stamp();
    let member = match s.discord.member_with_user_token(&user_token).await? {
        Membership::Member(m) => m,
        Membership::NotMember => {
            return Ok(page(
                "Not a member",
                "Your Discord account is not in the org's Discord server, so it cannot use Fleetcomms.",
            ));
        }
    };
    let Some(discord_user) = member.user.clone() else {
        anyhow::bail!("Discord returned no user")
    };
    let Some(role) = s.discord.config().map_roles(&member.roles) else {
        db::audit(
            &s.db,
            &format!("discord:{}", discord_user.id),
            "login_refused",
            "no mapped role",
        )
        .await;
        return Ok(page(
            "No access yet",
            "You are in the org's Discord server but hold none of the roles that give access. Ask an officer.",
        ));
    };
    let lock = s.user_lock(&discord_user.id);
    let _held = lock.lock().await;
    let Some(user) = db::upsert_discord_user(
        &s.db,
        &discord_user.id,
        &member.display_name(),
        role,
        checked_at,
    )
    .await?
    else {
        return Ok(page(
            "Access removed",
            "Your access was removed while you were signing in. If you are back in the org's Discord server, try again.",
        ));
    };
    let login_code = db::put_login_code(&s.db, &user.id).await?;
    tracing::info!(
        user = %user.id,
        discord_roles = ?member.roles,
        mapped = role.as_str(),
        "Discord login"
    );
    db::audit(&s.db, &user.id, "login", role.as_str()).await;

    let mut back = url::Url::parse(&format!("http://127.0.0.1:{port}/callback"))?;
    back.query_pairs_mut()
        .append_pair("code", &login_code)
        .append_pair("state", &client_state);
    Ok(Redirect::to(back.as_str()).into_response())
}

/// Bind or check the device key, then open a session.
async fn open_session(
    s: &AppState,
    user: db::User,
    device_key: &[u8],
) -> ApiResult<SessionResponse> {
    match &user.device_public_key {
        None => {
            db::set_device_key(&s.db, &user.id, device_key).await?;
            db::audit(
                &s.db,
                &user.id,
                "device_key_bound",
                &key_fingerprint(device_key),
            )
            .await;
        }
        Some(k) if k.as_slice() != device_key => {
            // A new install or a new PC. Allowed, but recorded and visible to others
            // as a changed fingerprint.
            db::set_device_key(&s.db, &user.id, device_key).await?;
            db::audit(
                &s.db,
                &user.id,
                "device_key_changed",
                &format!("{} -> {}", key_fingerprint(k), key_fingerprint(device_key)),
            )
            .await;
        }
        Some(_) => {}
    }
    let user = db::get_user(&s.db, &user.id)
        .await?
        .ok_or(ApiError::Unauthorized)?;
    // Inserted only if the account is still enabled at this moment.
    let (sid, refresh_token) = db::create_session(&s.db, &user.id, s.cfg.refresh_token_ttl_days)
        .await?
        .ok_or(ApiError::Unauthorized)?;
    session_response(s, &user, &sid, refresh_token)
}

fn session_response(
    s: &AppState,
    user: &db::User,
    sid: &str,
    refresh_token: String,
) -> ApiResult<SessionResponse> {
    Ok(SessionResponse {
        access_token: s
            .tokens
            .issue(&user.id, sid, user.role, &user.display_name)?,
        expires_in: s.tokens.ttl_secs,
        refresh_token,
        user: user.info(),
    })
}

async fn exchange(
    State(s): State<AppState>,
    Json(req): Json<ExchangeRequest>,
) -> ApiResult<Json<SessionResponse>> {
    let device_key = verify_device_proof(&req.device_public_key, &req.signature, &req.code)?;
    let user_id = db::take_login_code(&s.db, &req.code)
        .await?
        .ok_or(ApiError::Unauthorized)?;
    let user = db::get_user(&s.db, &user_id)
        .await?
        .ok_or(ApiError::Unauthorized)?;
    if user.disabled {
        return Err(ApiError::Unauthorized);
    }
    Ok(Json(open_session(&s, user, &device_key).await?))
}

async fn redeem_invite(
    State(s): State<AppState>,
    Json(req): Json<RedeemInviteRequest>,
) -> ApiResult<Json<SessionResponse>> {
    let name = req.display_name.trim();
    if name.is_empty() || name.chars().count() > 32 {
        return Err(ApiError::BadRequest(
            "display name must be 1 to 32 characters".into(),
        ));
    }
    let device_key = verify_device_proof(&req.device_public_key, &req.signature, &req.code)?;
    let Some((user, sid, refresh_token)) = db::redeem_invite(
        &s.db,
        &req.code,
        name,
        &device_key,
        s.cfg.refresh_token_ttl_days,
    )
    .await?
    else {
        return Err(ApiError::Forbidden(
            "invite code is unknown, used or expired".into(),
        ));
    };
    db::audit(
        &s.db,
        &user.id,
        "invite_redeemed",
        &format!("{name} as {}", user.role),
    )
    .await;
    Ok(Json(session_response(&s, &user, &sid, refresh_token)?))
}

async fn refresh(
    State(s): State<AppState>,
    Json(req): Json<RefreshRequest>,
) -> ApiResult<Json<SessionResponse>> {
    let (sid, user_id, new_refresh) =
        db::rotate_refresh(&s.db, &req.refresh_token, s.cfg.refresh_token_ttl_days)
            .await?
            .ok_or(ApiError::Unauthorized)?;
    let user = db::get_user(&s.db, &user_id)
        .await?
        .ok_or(ApiError::Unauthorized)?;
    if user.disabled {
        db::revoke_session(&s.db, &sid).await?;
        return Err(ApiError::Unauthorized);
    }
    // Promotions and demotions in Discord take effect here.
    if let Some(discord_id) = &user.discord_id
        && s.discord.has_bot()
    {
        let lock = s.user_lock(discord_id);
        let _held = lock.lock().await;
        let checked_at = db::stamp();
        match s.discord.member_with_bot(discord_id).await {
            Ok(Membership::Member(m)) => match s.discord.config().map_roles(&m.roles) {
                Some(role) => {
                    // A demotion ends this user's other sessions and drops them from
                    // voice rooms; this session continues with the lower role.
                    crate::bot::apply_role(
                        &s,
                        &user,
                        role,
                        Some(&m.display_name()),
                        checked_at,
                        Some(&sid),
                    )
                    .await?;
                }
                None => {
                    crate::bot::remove_access(&s, &user.id, "holds none of the mapped roles")
                        .await?;
                    return Err(ApiError::Unauthorized);
                }
            },
            Ok(Membership::NotMember) => {
                crate::bot::remove_access(&s, &user.id, "no longer in the Discord server").await?;
                return Err(ApiError::Unauthorized);
            }
            // Discord outage: keep the session on the last known role snapshot.
            Err(e) => {
                tracing::warn!(error = %e, user = %user.id, "role re-check failed; using last snapshot")
            }
        }
    }
    let user = db::get_user(&s.db, &user_id)
        .await?
        .ok_or(ApiError::Unauthorized)?;
    if user.disabled {
        return Err(ApiError::Unauthorized);
    }
    Ok(Json(session_response(&s, &user, &sid, new_refresh)?))
}

async fn logout(State(s): State<AppState>, AuthUser(c): AuthUser) -> ApiResult<()> {
    db::revoke_session(&s.db, &c.sid).await?;
    Ok(())
}

async fn me(State(s): State<AppState>, AuthUser(c): AuthUser) -> ApiResult<Json<UserInfo>> {
    let user = db::get_user(&s.db, &c.sub)
        .await?
        .ok_or(ApiError::Unauthorized)?;
    Ok(Json(user.info()))
}

// --- Channels and groups ---------------------------------------------------------

async fn list_channels(State(s): State<AppState>, _: AuthUser) -> ApiResult<Json<Vec<Channel>>> {
    Ok(Json(db::list_channels(&s.db).await?))
}

fn check_name(name: &str) -> ApiResult<&str> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 48 {
        return Err(ApiError::BadRequest(
            "name must be 1 to 48 characters".into(),
        ));
    }
    Ok(name)
}

async fn create_channel(
    State(s): State<AppState>,
    AuthUser(c): AuthUser,
    Json(req): Json<CreateChannelRequest>,
) -> ApiResult<Json<Channel>> {
    if !c.role.can_manage_channels() {
        return Err(ApiError::Forbidden(
            "only Org admins create channels".into(),
        ));
    }
    let ch = db::create_channel(&s.db, check_name(&req.name)?).await?;
    db::audit(&s.db, &c.sub, "channel_created", &ch.name).await;
    Ok(Json(ch))
}

async fn create_group(
    State(s): State<AppState>,
    AuthUser(c): AuthUser,
    Path(channel_id): Path<String>,
    Json(req): Json<CreateGroupRequest>,
) -> ApiResult<Json<Group>> {
    if !c.role.can_manage_groups() {
        return Err(ApiError::Forbidden(
            "only Fleet command and Org admins create groups".into(),
        ));
    }
    if !db::channel_exists(&s.db, &channel_id).await? {
        return Err(ApiError::NotFound("no such channel".into()));
    }
    let g = db::create_group(
        &s.db,
        &channel_id,
        check_name(&req.name)?,
        req.guests_may_talk,
    )
    .await?;
    db::audit(
        &s.db,
        &c.sub,
        "group_created",
        &format!("{} in {channel_id}", g.name),
    )
    .await;
    Ok(Json(g))
}

async fn voice_token(
    State(s): State<AppState>,
    AuthUser(c): AuthUser,
    Json(req): Json<VoiceTokenRequest>,
) -> ApiResult<Json<VoiceTokenResponse>> {
    let (group, _channel) = db::get_group(&s.db, &req.group_id)
        .await?
        .ok_or_else(|| ApiError::NotFound("no such group".into()))?;
    let user = db::get_user(&s.db, &c.sub)
        .await?
        .ok_or(ApiError::Unauthorized)?;
    let access = voice::access_for(c.role, &group, req.listen_only);
    let room = voice::room_name(&group.id);
    let fingerprint = user.device_public_key.as_deref().map(key_fingerprint);
    let token = s.voice.mint(
        &voice::Participant {
            identity: &user.id,
            name: &user.display_name,
            role: c.role,
            key_fingerprint: fingerprint.as_deref(),
        },
        &room,
        access,
    )?;
    Ok(Json(VoiceTokenResponse {
        url: s.voice.url().to_string(),
        token,
        room,
        access,
    }))
}

// --- Invites and admin -------------------------------------------------------------

async fn create_invite(
    State(s): State<AppState>,
    AuthUser(c): AuthUser,
    Json(req): Json<CreateInviteRequest>,
) -> ApiResult<Json<InviteResponse>> {
    let Some(max) = c.role.max_invite_role() else {
        return Err(ApiError::Forbidden(
            "only Fleet command and Org admins issue invites".into(),
        ));
    };
    if req.role > max {
        return Err(ApiError::Forbidden(format!("you can invite up to {max}")));
    }
    let hours = req.expires_in_hours.unwrap_or(48).clamp(1, 24 * 30);
    let (code, expires_at) = db::create_invite(&s.db, req.role, &c.sub, hours).await?;
    db::audit(
        &s.db,
        &c.sub,
        "invite_issued",
        &format!("{} for {hours}h", req.role),
    )
    .await;
    Ok(Json(InviteResponse {
        code,
        role: req.role,
        expires_at,
    }))
}

#[derive(Deserialize)]
struct AuditQuery {
    limit: Option<i64>,
}

async fn audit_log(
    State(s): State<AppState>,
    AuthUser(c): AuthUser,
    Query(q): Query<AuditQuery>,
) -> ApiResult<Json<Vec<db::AuditEntry>>> {
    if c.role != AppRole::OrgAdmin {
        return Err(ApiError::Forbidden(
            "only Org admins read the audit log".into(),
        ));
    }
    Ok(Json(
        db::audit_log(&s.db, q.limit.unwrap_or(100).clamp(1, 1000)).await?,
    ))
}

/// LiveKit calls this for room events. A grant minted before someone lost access
/// stays valid until it expires, so when a disabled or unknown account joins a
/// room, remove it straight away.
async fn livekit_webhook(
    State(s): State<AppState>,
    headers: axum::http::HeaderMap,
    body: String,
) -> ApiResult<()> {
    let auth = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .ok_or(ApiError::Unauthorized)?;
    let event = s
        .voice
        .receive_webhook(&body, auth)
        .map_err(|_| ApiError::Unauthorized)?;
    if event.event != "participant_joined" {
        return Ok(());
    }
    let (Some(room), Some(p)) = (event.room, event.participant) else {
        return Ok(());
    };
    let allowed = matches!(db::get_user(&s.db, &p.identity).await?, Some(u) if !u.disabled);
    if !allowed {
        tracing::warn!(identity = %p.identity, room = %room.name, "removed account joined a room; removing it");
        // Answer with an error if LiveKit refuses, so the failure is visible and
        // LiveKit's webhook retry gets another go.
        s.voice
            .try_remove_from_room(&room.name, &p.identity)
            .await?;
        db::audit(
            &s.db,
            "livekit",
            "removed_from_room",
            &format!("{} from {}", p.identity, room.name),
        )
        .await;
    }
    Ok(())
}
