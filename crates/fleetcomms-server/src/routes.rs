//! HTTP API of the org server.

use crate::auth::{AuthUser, verify_device_proof};
use crate::discord::Membership;
use crate::error::ApiError;
use crate::plan::{self, Ctx};
use crate::{AppState, Audience, db, voice};
use axum::extract::ws::{WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{delete, get, patch, post};
use axum::{Json, Router};
use fleetcomms_proto::*;
use serde::Deserialize;

pub fn router(state: AppState) -> Router {
    let limits = axum::middleware::from_fn_with_state(state.clone(), crate::limits::limit);
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/auth/discord/start", get(discord_start))
        .route("/auth/discord/callback", get(discord_callback))
        .route("/auth/exchange", post(exchange))
        .route("/auth/refresh", post(refresh))
        .route("/auth/logout", post(logout))
        .route("/auth/invite", post(redeem_invite))
        .route("/me", get(me))
        .route("/me/status", axum::routing::put(set_status))
        .route("/channels", get(list_channels).post(create_channel))
        .route("/channels/{id}", patch(update_channel))
        .route("/channels/{id}/groups", post(create_group))
        .route("/channels/{id}/roster", get(roster))
        .route("/channels/{id}/assign", post(assign))
        .route("/channels/{id}/members/{user}", delete(unassign))
        .route("/channels/{id}/leads", post(set_lead))
        .route("/channels/{id}/commanders", post(set_commander))
        .route("/channels/{id}/mute", post(mute))
        .route("/channels/{id}/kick", post(kick))
        .route("/channels/{id}/apply-template", post(apply_template))
        .route("/groups/{id}", patch(update_group).delete(delete_group))
        .route("/users", get(list_users))
        .route("/templates", get(list_templates).post(save_template))
        .route("/voice/plan", post(voice_plan))
        .route("/events", get(events))
        .route("/invites", post(create_invite))
        .route("/admin/audit", get(audit_log))
        .route("/livekit/webhook", post(livekit_webhook))
        .merge(crate::chat::router())
        .merge(crate::mls::router())
        .layer(limits)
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

    let tokens = s.discord.exchange_code(&code).await?;
    // Taken before asking Discord, so a removal that lands after this moment wins.
    let checked_at = db::stamp();
    let member = match s
        .discord
        .member_with_user_token(&tokens.access_token)
        .await?
    {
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
    // Kept (sealed) so roles can be re-checked without a bot.
    if !s.discord.has_bot()
        && let Err(e) = crate::recheck::save(s, &user.id, &tokens).await
    {
        tracing::warn!(error = %e, user = %user.id, "could not keep the Discord token");
    }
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
    // Promotions, demotions and departures in Discord take effect here: with
    // the bot on every refresh, else with the person's own Discord token
    // every 15 minutes. Roles Discord could not confirm for a day end the
    // session.
    if let Some(discord_id) = &user.discord_id {
        let lock = s.user_lock(discord_id);
        let _held = lock.lock().await;
        let checked_at = db::stamp();
        let asked = if s.discord.has_bot() {
            Some(s.discord.member_with_bot(discord_id).await.map(Some))
        } else if crate::recheck::due(&user) {
            Some(crate::recheck::membership(&s, &user.id).await)
        } else {
            None
        };
        match asked {
            Some(Ok(Some(Membership::Member(m)))) => match s.discord.config().map_roles(&m.roles) {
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
            Some(Ok(Some(Membership::NotMember))) => {
                crate::bot::remove_access(&s, &user.id, "no longer in the Discord server").await?;
                let _ = crate::recheck::forget(&s, &user.id).await;
                return Err(ApiError::Unauthorized);
            }
            // Nothing could be asked (no stored token), or Discord did not
            // answer: keep the last known roles while they are fresh enough.
            Some(Ok(None)) | Some(Err(_)) | None => {
                if let Some(Err(e)) = &asked {
                    tracing::warn!(error = %e, user = %user.id, "role re-check failed; using last snapshot");
                }
                if crate::recheck::too_old(&user) {
                    db::revoke_session(&s.db, &sid).await?;
                    db::audit(
                        &s.db,
                        &user.id,
                        "session_ended",
                        "roles not confirmed by Discord for a day",
                    )
                    .await;
                    return Err(ApiError::Unauthorized);
                }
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

/// Away or back; everyone sees it in rosters and the overlay.
async fn set_status(
    State(s): State<AppState>,
    AuthUser(c): AuthUser,
    Json(req): Json<StatusRequest>,
) -> ApiResult<()> {
    db::set_away(&s.db, &c.sub, req.away).await?;
    s.send(
        Audience::All,
        ServerEvent::Away {
            user_id: c.sub.clone(),
            away: req.away,
        },
    );
    Ok(())
}

// --- Channels and groups ---------------------------------------------------------

/// Channel settings, for the people who run it: voice activation allowed or
/// push-to-talk only.
async fn update_channel(
    State(s): State<AppState>,
    AuthUser(c): AuthUser,
    Path(channel_id): Path<String>,
    Json(req): Json<UpdateChannelRequest>,
) -> ApiResult<Json<Channel>> {
    runner(&s, &channel_id, &c.sub).await?;
    if let Some(on) = req.voice_activation {
        db::set_voice_activation(&s.db, &channel_id, on).await?;
        db::audit(
            &s.db,
            &c.sub,
            if on {
                "voice_activation_allowed"
            } else {
                "push_to_talk_required"
            },
            &channel_id,
        )
        .await;
        // Clients learn it from their next plan.
        s.plan_changed(&channel_id);
    }
    db::get_channel(&s.db, &channel_id)
        .await?
        .map(Json)
        .ok_or_else(|| ApiError::NotFound("no such channel".into()))
}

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

/// The caller's place in a channel.
async fn ctx(s: &AppState, channel_id: &str, user_id: &str) -> ApiResult<Ctx> {
    if !db::channel_exists(&s.db, channel_id).await? {
        return Err(ApiError::NotFound("no such channel".into()));
    }
    Ctx::load(&s.db, channel_id, user_id)
        .await?
        .ok_or(ApiError::Unauthorized)
}

/// Load the caller's context and require that they run the channel.
async fn runner(s: &AppState, channel_id: &str, user_id: &str) -> ApiResult<Ctx> {
    let ctx = ctx(s, channel_id, user_id).await?;
    if !ctx.runs {
        return Err(ApiError::Forbidden(
            "only Org admins and the Fleet command members who run this channel may do that".into(),
        ));
    }
    Ok(ctx)
}

async fn create_group(
    State(s): State<AppState>,
    AuthUser(c): AuthUser,
    Path(channel_id): Path<String>,
    Json(req): Json<CreateGroupRequest>,
) -> ApiResult<Json<Group>> {
    let ctx = runner(&s, &channel_id, &c.sub).await?;
    if req.kind == GroupKind::Command && ctx.command_net().is_some() {
        return Err(ApiError::Conflict(
            "this channel already has a command net".into(),
        ));
    }
    let g = db::create_group(
        &s.db,
        &channel_id,
        check_name(&req.name)?,
        req.guests_may_talk,
        req.kind,
    )
    .await?;
    db::audit(
        &s.db,
        &c.sub,
        "group_created",
        &format!("{} ({:?}) in {channel_id}", g.name, g.kind),
    )
    .await;
    s.plan_changed(&channel_id);
    Ok(Json(g))
}

async fn update_group(
    State(s): State<AppState>,
    AuthUser(c): AuthUser,
    Path(group_id): Path<String>,
    Json(mut req): Json<UpdateGroupRequest>,
) -> ApiResult<Json<Group>> {
    let (_, channel_id) = db::get_group(&s.db, &group_id)
        .await?
        .ok_or_else(|| ApiError::NotFound("no such group".into()))?;
    runner(&s, &channel_id, &c.sub).await?;
    if let Some(name) = &req.name {
        req.name = Some(check_name(name)?.to_string());
    }
    db::update_group(&s.db, &group_id, &req).await?;
    let (g, _) = db::get_group(&s.db, &group_id)
        .await?
        .ok_or_else(|| ApiError::NotFound("no such group".into()))?;
    db::audit(
        &s.db,
        &c.sub,
        "group_updated",
        &format!(
            "{} {}",
            g.id,
            serde_json::to_string(&req).unwrap_or_default()
        ),
    )
    .await;
    // Monitors may have lost access, and guests may have gained or lost talk.
    if req.monitor_allowed == Some(false) || req.guests_may_talk.is_some() {
        enforce_room(&s, &channel_id, &voice::room_name(&g.id)).await;
    }
    s.plan_changed(&channel_id);
    Ok(Json(g))
}

async fn delete_group(
    State(s): State<AppState>,
    AuthUser(c): AuthUser,
    Path(group_id): Path<String>,
) -> ApiResult<()> {
    let (g, channel_id) = db::get_group(&s.db, &group_id)
        .await?
        .ok_or_else(|| ApiError::NotFound("no such group".into()))?;
    runner(&s, &channel_id, &c.sub).await?;
    let members = db::delete_group(&s.db, &group_id).await?;
    db::audit(
        &s.db,
        &c.sub,
        "group_dissolved",
        &format!(
            "{} in {channel_id}, {} members unassigned",
            g.name,
            members.len()
        ),
    )
    .await;
    s.plan_changed(&channel_id);
    // Clear the room; anyone in it was assigned there or monitoring it.
    let voice = s.voice.clone();
    let room = voice::room_name(&group_id);
    tokio::spawn(async move {
        for p in voice.participants(&room).await.unwrap_or_default() {
            voice.remove_from_room(&room, &p).await;
        }
    });
    Ok(())
}

// --- Rosters, assignments and moderation ----------------------------------------------

async fn roster(
    State(s): State<AppState>,
    AuthUser(c): AuthUser,
    Path(channel_id): Path<String>,
) -> ApiResult<Json<Roster>> {
    let ctx = ctx(&s, &channel_id, &c.sub).await?;
    if ctx.flags.kicked && !ctx.runs {
        return Err(ApiError::Forbidden(
            "you were removed from this channel".into(),
        ));
    }
    Ok(Json(Roster {
        commanders: db::commanders(&s.db, &channel_id).await?,
        members: db::roster_members(&s.db, &channel_id).await?,
        channel: ctx.channel,
    }))
}

async fn list_users(
    State(s): State<AppState>,
    AuthUser(c): AuthUser,
) -> ApiResult<Json<Vec<UserSummary>>> {
    // Members look people up for direct chats and ad-hoc groups; guests do not.
    if c.role == AppRole::Guest {
        return Err(ApiError::Forbidden("guests cannot list accounts".into()));
    }
    Ok(Json(db::list_users(&s.db).await?))
}

async fn target_user(s: &AppState, user_id: &str) -> ApiResult<db::User> {
    match db::get_user(&s.db, user_id).await? {
        Some(u) if !u.disabled => Ok(u),
        _ => Err(ApiError::NotFound("no such account".into())),
    }
}

/// Move someone into a group and drop them from the old group's room straight
/// away; their client gets the new plan over the events socket.
async fn move_out(s: &AppState, channel_id: &str, user_id: &str, old_group: Option<String>) {
    s.plan_changed(channel_id);
    if let Some(old) = old_group {
        let s = s.clone();
        let (channel_id, user_id) = (channel_id.to_string(), user_id.to_string());
        tokio::spawn(async move {
            enforce_user(&s, &channel_id, &user_id, Some(&voice::room_name(&old))).await;
        });
    }
}

async fn assign(
    State(s): State<AppState>,
    AuthUser(c): AuthUser,
    Path(channel_id): Path<String>,
    Json(req): Json<AssignRequest>,
) -> ApiResult<()> {
    let ctx = runner(&s, &channel_id, &c.sub).await?;
    let g = ctx
        .group(&req.group_id)
        .ok_or_else(|| ApiError::NotFound("no such group in this channel".into()))?;
    let user = target_user(&s, &req.user_id).await?;
    let old = db::assign(&s.db, &channel_id, &user.id, &g.id, &c.sub).await?;
    db::audit(
        &s.db,
        &c.sub,
        "member_assigned",
        &format!("{} to {} in {channel_id}", user.id, g.name),
    )
    .await;
    move_out(&s, &channel_id, &user.id, old).await;
    Ok(())
}

/// Leave a channel, or (for its runners) take someone out of their group.
async fn unassign(
    State(s): State<AppState>,
    AuthUser(c): AuthUser,
    Path((channel_id, user_id)): Path<(String, String)>,
) -> ApiResult<()> {
    if user_id != c.sub {
        runner(&s, &channel_id, &c.sub).await?;
    }
    let old = db::unassign(&s.db, &channel_id, &user_id).await?;
    db::audit(
        &s.db,
        &c.sub,
        "member_unassigned",
        &format!("{user_id} in {channel_id}"),
    )
    .await;
    move_out(&s, &channel_id, &user_id, old).await;
    Ok(())
}

async fn set_lead(
    State(s): State<AppState>,
    AuthUser(c): AuthUser,
    Path(channel_id): Path<String>,
    Json(req): Json<UserFlagRequest>,
) -> ApiResult<()> {
    runner(&s, &channel_id, &c.sub).await?;
    if !db::set_lead(&s.db, &channel_id, &req.user_id, req.on).await? {
        return Err(ApiError::BadRequest(
            "assign them to a group in this channel first".into(),
        ));
    }
    db::audit(
        &s.db,
        &c.sub,
        if req.on {
            "lead_appointed"
        } else {
            "lead_removed"
        },
        &format!("{} in {channel_id}", req.user_id),
    )
    .await;
    s.plan_changed(&channel_id);
    if !req.on {
        let s = s.clone();
        tokio::spawn(async move {
            enforce_user(&s, &channel_id, &req.user_id, None).await;
        });
    }
    Ok(())
}

async fn set_commander(
    State(s): State<AppState>,
    AuthUser(c): AuthUser,
    Path(channel_id): Path<String>,
    Json(req): Json<UserFlagRequest>,
) -> ApiResult<()> {
    if c.role != AppRole::OrgAdmin {
        return Err(ApiError::Forbidden(
            "only Org admins appoint who runs a channel".into(),
        ));
    }
    if !db::channel_exists(&s.db, &channel_id).await? {
        return Err(ApiError::NotFound("no such channel".into()));
    }
    let user = target_user(&s, &req.user_id).await?;
    if req.on && user.role < AppRole::FleetCommand {
        return Err(ApiError::BadRequest(format!(
            "{} is {}; only Fleet command can run a channel",
            user.display_name, user.role
        )));
    }
    db::set_commander(&s.db, &channel_id, &user.id, req.on, &c.sub).await?;
    db::audit(
        &s.db,
        &c.sub,
        if req.on {
            "commander_appointed"
        } else {
            "commander_removed"
        },
        &format!("{} in {channel_id}", user.id),
    )
    .await;
    s.plan_changed(&channel_id);
    if !req.on {
        let s = s.clone();
        tokio::spawn(async move {
            enforce_user(&s, &channel_id, &user.id, None).await;
        });
    }
    Ok(())
}

/// Runners may moderate anyone but other runners; group leads may moderate
/// plain members of their own group.
async fn moderator(s: &AppState, channel_id: &str, caller: &str, target: &str) -> ApiResult<()> {
    if caller == target {
        return Err(ApiError::BadRequest(
            "you cannot do that to yourself".into(),
        ));
    }
    let me = ctx(s, channel_id, caller).await?;
    let them = ctx(s, channel_id, target).await?;
    if them.runs {
        return Err(ApiError::Forbidden(
            "people who run the channel cannot be muted or kicked here".into(),
        ));
    }
    if me.runs {
        return Ok(());
    }
    let same_group = matches!((me.primary(), them.primary()), (Some(a), Some(b)) if a.id == b.id);
    if me.standing().is_lead && same_group && !them.standing().is_lead {
        return Ok(());
    }
    Err(ApiError::Forbidden(
        "only Fleet command, or the lead of their group, may do that".into(),
    ))
}

async fn mute(
    State(s): State<AppState>,
    AuthUser(c): AuthUser,
    Path(channel_id): Path<String>,
    Json(req): Json<UserFlagRequest>,
) -> ApiResult<()> {
    moderator(&s, &channel_id, &c.sub, &req.user_id).await?;
    db::set_muted(&s.db, &channel_id, &req.user_id, req.on).await?;
    db::audit(
        &s.db,
        &c.sub,
        if req.on { "muted" } else { "unmuted" },
        &format!("{} in {channel_id}", req.user_id),
    )
    .await;
    s.notify(
        Some(&req.user_id),
        ServerEvent::Muted {
            channel_id: channel_id.clone(),
            muted: req.on,
        },
    );
    s.plan_changed(&channel_id);
    if req.on {
        let s = s.clone();
        tokio::spawn(async move {
            enforce_user(&s, &channel_id, &req.user_id, None).await;
        });
    }
    Ok(())
}

async fn kick(
    State(s): State<AppState>,
    AuthUser(c): AuthUser,
    Path(channel_id): Path<String>,
    Json(req): Json<UserFlagRequest>,
) -> ApiResult<()> {
    moderator(&s, &channel_id, &c.sub, &req.user_id).await?;
    if !req.on {
        db::unkick(&s.db, &channel_id, &req.user_id).await?;
        db::audit(
            &s.db,
            &c.sub,
            "unkicked",
            &format!("{} in {channel_id}", req.user_id),
        )
        .await;
        return Ok(());
    }
    db::kick(&s.db, &channel_id, &req.user_id).await?;
    db::audit(
        &s.db,
        &c.sub,
        "kicked",
        &format!("{} from {channel_id}", req.user_id),
    )
    .await;
    s.notify(
        Some(&req.user_id),
        ServerEvent::Kicked {
            channel_id: channel_id.clone(),
        },
    );
    s.plan_changed(&channel_id);
    let s = s.clone();
    tokio::spawn(async move {
        enforce_user(&s, &channel_id, &req.user_id, None).await;
    });
    Ok(())
}

// --- Templates ---------------------------------------------------------------------

async fn list_templates(
    State(s): State<AppState>,
    AuthUser(c): AuthUser,
) -> ApiResult<Json<Vec<Template>>> {
    if !c.role.can_manage_groups() {
        return Err(ApiError::Forbidden(
            "only Fleet command and Org admins use templates".into(),
        ));
    }
    Ok(Json(db::list_templates(&s.db).await?))
}

async fn save_template(
    State(s): State<AppState>,
    AuthUser(c): AuthUser,
    Json(req): Json<CreateTemplateRequest>,
) -> ApiResult<Json<Template>> {
    if !c.role.can_manage_groups() {
        return Err(ApiError::Forbidden(
            "only Fleet command and Org admins save templates".into(),
        ));
    }
    let name = check_name(&req.name)?;
    if req.groups.is_empty() || req.groups.len() > 32 {
        return Err(ApiError::BadRequest("a template has 1 to 32 groups".into()));
    }
    let mut groups = Vec::new();
    for g in &req.groups {
        groups.push(TemplateGroup {
            name: check_name(&g.name)?.to_string(),
            kind: g.kind,
        });
    }
    if groups
        .iter()
        .filter(|g| g.kind == GroupKind::Command)
        .count()
        > 1
    {
        return Err(ApiError::BadRequest(
            "a template has at most one command net".into(),
        ));
    }
    let t = db::save_template(&s.db, name, &groups, &c.sub).await?;
    db::audit(&s.db, &c.sub, "template_saved", &t.name).await;
    Ok(Json(t))
}

async fn apply_template(
    State(s): State<AppState>,
    AuthUser(c): AuthUser,
    Path(channel_id): Path<String>,
    Json(req): Json<ApplyTemplateRequest>,
) -> ApiResult<Json<Vec<Group>>> {
    runner(&s, &channel_id, &c.sub).await?;
    let t = db::get_template(&s.db, &req.template_id)
        .await?
        .ok_or_else(|| ApiError::NotFound("no such template".into()))?;
    let added = db::apply_template(&s.db, &channel_id, &t.groups).await?;
    db::audit(
        &s.db,
        &c.sub,
        "template_applied",
        &format!("{} to {channel_id}, {} groups added", t.name, added.len()),
    )
    .await;
    s.plan_changed(&channel_id);
    Ok(Json(added))
}

// --- Voice -----------------------------------------------------------------------------

/// The rooms to be in for one channel, each with its own token: own group,
/// command net, broadcast net and any monitored groups.
async fn voice_plan(
    State(s): State<AppState>,
    AuthUser(c): AuthUser,
    Json(req): Json<VoicePlanRequest>,
) -> ApiResult<Json<VoicePlan>> {
    let mut ctx = ctx(&s, &req.channel_id, &c.sub).await?;
    if ctx.flags.kicked && !ctx.runs {
        return Err(ApiError::Forbidden(
            "you were removed from this channel; Fleet command can assign you again".into(),
        ));
    }
    if let Some(gid) = &req.join_group
        && ctx.assignment.as_ref().is_none_or(|a| &a.group_id != gid)
    {
        let g = ctx
            .group(gid)
            .ok_or_else(|| ApiError::NotFound("no such group in this channel".into()))?;
        if !ctx.runs {
            if g.kind == GroupKind::Command {
                return Err(ApiError::Forbidden(
                    "the command net is for group leads and Fleet command".into(),
                ));
            }
            if g.locked {
                return Err(ApiError::Forbidden(format!(
                    "{} is locked; Fleet command assigns its members",
                    g.name
                )));
            }
            if ctx
                .assignment
                .as_ref()
                .is_some_and(|a| a.assigned_by != c.sub)
            {
                return Err(ApiError::Forbidden(
                    "Fleet command put you in your group; ask them to move you".into(),
                ));
            }
        }
        let name = g.name.clone();
        let old = db::assign(&s.db, &req.channel_id, &c.sub, gid, &c.sub).await?;
        db::audit(
            &s.db,
            &c.sub,
            "joined_group",
            &format!("{name} in {}", req.channel_id),
        )
        .await;
        move_out(&s, &req.channel_id, &c.sub, old).await;
        ctx = Ctx::load(&s.db, &req.channel_id, &c.sub)
            .await?
            .ok_or(ApiError::Unauthorized)?;
    }
    if !ctx.present() {
        return Err(ApiError::BadRequest(
            "pick a group to join in this channel".into(),
        ));
    }

    let mut nets = ctx.base_nets();
    for gid in &req.monitor {
        if nets.iter().any(|n| &n.id == gid) {
            continue;
        }
        let name = ctx.group(gid).map(|g| g.name.clone());
        let Some(n) = ctx.monitor(gid) else {
            return Err(ApiError::Forbidden(match name {
                Some(name) => format!("you may not monitor {name}"),
                None => "no such group in this channel".into(),
            }));
        };
        nets.push(n);
    }

    let fingerprint = ctx.user.device_public_key.as_deref().map(key_fingerprint);
    let who = voice::Participant {
        identity: &ctx.user.id,
        name: &ctx.user.display_name,
        role: ctx.user.role,
        key_fingerprint: fingerprint.as_deref(),
    };
    let mut grants = Vec::new();
    for n in nets {
        let access = if req.listen_only {
            VoiceAccess::Listen
        } else {
            n.access
        };
        grants.push(NetGrant {
            token: s.voice.mint(&who, &n.room, access)?,
            net: n.net,
            id: n.id,
            name: n.name,
            room: n.room,
            access,
        });
    }
    Ok(Json(VoicePlan {
        url: s.voice.url().to_string(),
        voice_activation: ctx.channel.voice_activation,
        channel: ctx.channel.id,
        grants,
    }))
}

/// Bring one person in line with their plan in a channel's rooms: remove them
/// where they may not be, and stop them talking where they may only listen.
/// `extra_room` is checked too (a group they just left).
async fn enforce_user(s: &AppState, channel_id: &str, user_id: &str, extra_room: Option<&str>) {
    let Ok(Some(ctx)) = Ctx::load(&s.db, channel_id, user_id).await else {
        return;
    };
    let mut rooms = plan::rooms_of(&ctx.channel);
    if let Some(r) = extra_room
        && !rooms.iter().any(|x| x == r)
    {
        rooms.push(r.to_string());
    }
    for room in rooms {
        if let Err(e) = enforce_in_room(s, &ctx, &room, user_id).await
            && !voice::is_not_in_room(&e)
        {
            tracing::warn!(error = %e, user_id, room, "could not apply a change in a voice room");
        }
    }
}

/// Bring everyone in one room in line with their plan.
async fn enforce_room(s: &AppState, channel_id: &str, room: &str) {
    let s = s.clone();
    let (channel_id, room) = (channel_id.to_string(), room.to_string());
    tokio::spawn(async move {
        for identity in s.voice.participants(&room).await.unwrap_or_default() {
            if let Ok(Some(ctx)) = Ctx::load(&s.db, &channel_id, &identity).await
                && let Err(e) = enforce_in_room(&s, &ctx, &room, &identity).await
                && !voice::is_not_in_room(&e)
            {
                tracing::warn!(error = %e, identity, room, "could not apply a change in a voice room");
            }
        }
    });
}

async fn enforce_in_room(
    s: &AppState,
    ctx: &Ctx,
    room: &str,
    identity: &str,
) -> anyhow::Result<()> {
    let Some(r) = voice::RoomRef::parse(room) else {
        return Ok(());
    };
    match ctx.room_access(&r) {
        None => s.voice.try_remove_from_room(room, identity).await,
        Some(VoiceAccess::Listen) => s.voice.set_can_publish(room, identity, false).await,
        Some(VoiceAccess::Talk) => Ok(()),
    }
}

// --- Events --------------------------------------------------------------------------

/// `GET /events`: a WebSocket that pushes [`ServerEvent`]s as JSON text frames.
/// Closes when the session ends.
#[derive(Deserialize)]
struct EventsQuery {
    /// The client runs end-to-end encryption: count it as online for its groups.
    #[serde(default)]
    mls: bool,
}

async fn events(
    State(s): State<AppState>,
    AuthUser(c): AuthUser,
    Query(q): Query<EventsQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    let Some(slot) = s.socket_opened(&c.sub) else {
        return ApiError::TooMany("too many live-update connections for this account".into())
            .into_response();
    };
    // Clients only listen: small frames, nothing to buffer.
    ws.max_message_size(4096)
        .max_frame_size(4096)
        .on_upgrade(move |socket| async move {
            let _slot = slot;
            event_stream(s, c, q.mls, socket).await
        })
}

async fn event_stream(s: AppState, c: crate::auth::Claims, mls: bool, mut socket: WebSocket) {
    use axum::extract::ws::Message;
    use tokio::sync::broadcast::error::RecvError;
    let mut rx = s.events.subscribe();
    let _online = mls.then(|| s.mls_connected(&c.sub));
    // Messages from the client in the current 30 s check period.
    let mut inbound = 0u32;
    let mut check = tokio::time::interval(std::time::Duration::from_secs(30));
    loop {
        tokio::select! {
            ev = rx.recv() => match ev {
                Ok((to, ev)) => {
                    let for_me = match &to {
                        Audience::All => true,
                        Audience::User(u) => *u == c.sub,
                        Audience::Room(room) => crate::chat::can_read(&s.db, &c.sub, room).await,
                        Audience::Users(users) => mls && users.contains(&c.sub),
                    };
                    if !for_me {
                        continue;
                    }
                    let Ok(text) = serde_json::to_string(&ev) else { continue };
                    if socket.send(Message::Text(text.into())).await.is_err() {
                        return;
                    }
                }
                // Fell behind: the client cannot know what it missed, so make it re-plan.
                Err(RecvError::Lagged(_)) => {
                    let _ = socket.send(Message::Close(None)).await;
                    return;
                }
                Err(RecvError::Closed) => return,
            },
            msg = socket.recv() => match msg {
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => return,
                Some(Ok(_)) => {
                    // Clients send nothing but pings; a flood ends the connection.
                    inbound += 1;
                    if inbound > 60 {
                        let _ = socket.send(Message::Close(None)).await;
                        return;
                    }
                }
            },
            _ = check.tick() => {
                inbound = 0;
                // Revoked sessions and role changes end the stream.
                if !matches!(db::active_session_role(&s.db, &c.sid).await, Ok(Some(r)) if r == c.role) {
                    let _ = socket.send(Message::Close(None)).await;
                    return;
                }
            }
        }
    }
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

/// LiveKit calls this for room events. A grant stays valid until it expires
/// (two minutes), so it can outlive a removal, a move, a kick or a mute. When
/// someone joins a room, check them against what they may do there now:
/// remove them, or stop them talking.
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
    let room_ref = voice::RoomRef::parse(&room.name);
    let channel = match &room_ref {
        Some(r) => plan::channel_of_room(&s.db, r).await?,
        None => None,
    };
    let ctx = match &channel {
        Some(ch) => Ctx::load(&s.db, ch, &p.identity).await?,
        None => None,
    };
    let allowed = match (&ctx, &room_ref) {
        (Some(ctx), Some(r)) if !(ctx.flags.kicked && !ctx.runs) => ctx.room_access(r),
        _ => None,
    };
    let can_publish = p.permission.as_ref().is_some_and(|p| p.can_publish);
    match allowed {
        None => {
            tracing::warn!(identity = %p.identity, room = %room.name, "joined a room they may not be in; removing");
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
        Some(VoiceAccess::Listen) if can_publish => {
            tracing::warn!(identity = %p.identity, room = %room.name, "joined with talk rights they no longer have; making listen-only");
            s.voice
                .set_can_publish(&room.name, &p.identity, false)
                .await?;
        }
        Some(_) => {}
    }
    Ok(())
}
