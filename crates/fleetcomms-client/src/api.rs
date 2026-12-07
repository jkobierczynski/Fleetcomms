//! Client for the org server API. Refreshes the session as needed and keeps
//! the rotated refresh token on disk.

use crate::e2ee::{E2ee, UNREADABLE};
use crate::store::{self, Session};
use anyhow::{Context, Result, bail};
use fleetcomms_proto::*;
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::sync::{Arc, Mutex};

/// The signed-in session, shared by every clone of an [`Api`]: the app window,
/// its chat and voice all use one session, so a refresh by one is seen by all.
#[derive(Default)]
struct Auth {
    access_token: Option<String>,
    session: Option<Session>,
}

#[derive(Clone)]
pub struct Api {
    http: reqwest::Client,
    server: String,
    auth: Arc<Mutex<Auth>>,
    /// One refresh at a time; the others wait and use its result.
    refreshing: Arc<tokio::sync::Mutex<()>>,
    /// This device's end-to-end encryption, made on first use.
    e2ee: Arc<std::sync::OnceLock<Arc<E2ee>>>,
}

/// The server refused the refresh token.
struct Rejected;

/// The server answered 409 Conflict (someone else changed the thing first).
#[derive(Debug)]
pub struct Conflict(pub String);

impl std::fmt::Display for Conflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Conflict {}

/// Was this error a 409 Conflict from the server?
pub fn is_conflict(e: &anyhow::Error) -> bool {
    e.downcast_ref::<Conflict>().is_some()
}

impl Api {
    /// Credentials only travel over HTTPS. Plain HTTP is accepted for this
    /// machine only (`localhost`, `127.0.0.1`, `[::1]`), for local testing.
    pub fn new(server: &str) -> Result<Self> {
        let url = url::Url::parse(server).context("invalid server URL")?;
        let local = matches!(
            url.host_str(),
            Some("localhost" | "127.0.0.1" | "[::1]" | "::1")
        );
        match url.scheme() {
            "https" => {}
            "http" if local => {}
            _ => bail!(
                "the server URL must start with https:// (http:// is allowed only for localhost)"
            ),
        }
        Ok(Self {
            http: reqwest::Client::builder()
                .user_agent(concat!("fleetcomms-client/", env!("CARGO_PKG_VERSION")))
                .timeout(std::time::Duration::from_secs(15))
                // A redirect could move credentials off HTTPS or to another host.
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("reqwest client"),
            server: server.trim_end_matches('/').to_string(),
            auth: Arc::default(),
            refreshing: Arc::default(),
            e2ee: Arc::default(),
        })
    }

    /// Resume the saved session, refreshing it so roles are current.
    pub async fn resume() -> Result<Self> {
        let Some(session) = store::load_session()? else {
            bail!("not signed in: run `fleetcomms login --server <url>` first");
        };
        let mut api = Api::new(&session.server)?;
        api.auth.lock().expect("auth").session = Some(session);
        api.refresh().await?;
        Ok(api)
    }

    pub fn server(&self) -> &str {
        &self.server
    }

    pub fn user(&self) -> Option<UserInfo> {
        let a = self.auth.lock().expect("auth");
        a.session.as_ref().map(|s| s.user.clone())
    }

    /// This device's end-to-end encryption.
    pub fn e2ee(&self) -> Result<Arc<E2ee>> {
        if let Some(e) = self.e2ee.get() {
            return Ok(e.clone());
        }
        let user = self.user().context("not signed in")?;
        let fp = user
            .key_fingerprint
            .context("the server has no device key for you: sign in again")?;
        let key = store::device_key()?;
        let e = Arc::new(E2ee::new(&user.id, &fp, key.to_bytes()));
        Ok(self.e2ee.get_or_init(|| e).clone())
    }

    /// Bring these rooms' encryption groups in step; returns the rooms that
    /// have keys.
    pub async fn e2ee_sync(&mut self, rooms: &[String]) -> Result<Vec<String>> {
        let e = self.e2ee()?;
        e.sync(self, rooms).await
    }

    /// Keys for a room, syncing it first if this device has none yet.
    async fn room_keys(&mut self, room: &str) -> Result<Arc<E2ee>> {
        let e = self.e2ee()?;
        // Asking to be added takes someone online a moment: wait a little.
        for wait in [0, 500, 1000, 1500, 2000] {
            if e.keys(room).is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(wait)).await;
            e.sync(self, &[room.to_string()]).await?;
        }
        if e.keys(room).is_none() {
            bail!(
                "this chat's encryption is not ready: waiting for someone in it to add this device"
            );
        }
        Ok(e)
    }

    /// Open sealed messages in place; text whose key this device lacks says so.
    pub async fn open_messages(&mut self, msgs: &mut [ChatMessage]) -> Result<()> {
        if msgs.iter().all(|m| m.sealed.is_none()) {
            return Ok(());
        }
        let e = self.e2ee()?;
        let mut missing: Vec<String> = msgs
            .iter()
            .filter(|m| m.sealed.is_some() && !e.can_open(m))
            .map(|m| m.room_id.clone())
            .collect();
        missing.sort();
        missing.dedup();
        if !missing.is_empty()
            && let Err(err) = e.sync(self, &missing).await
        {
            tracing::warn!(error = %err, "encryption sync failed");
        }
        for m in msgs {
            if !e.open_message(m) {
                m.body = UNREADABLE.into();
            }
        }
        Ok(())
    }

    fn token(&self) -> Result<String> {
        let a = self.auth.lock().expect("auth");
        a.access_token.clone().context("not signed in")
    }

    /// Get a fresh access token now.
    async fn refresh(&mut self) -> Result<()> {
        let _one = self.refreshing.clone().lock_owned().await;
        self.refresh_locked().await
    }

    /// The access token `used` was refused: refresh, unless another part of
    /// the app already did since.
    async fn refresh_after(&mut self, used: &str) -> Result<()> {
        let _one = self.refreshing.clone().lock_owned().await;
        if self.auth.lock().expect("auth").access_token.as_deref() != Some(used) {
            return Ok(());
        }
        self.refresh_locked().await
    }

    async fn refresh_locked(&mut self) -> Result<()> {
        let mine = {
            let a = self.auth.lock().expect("auth");
            a.session
                .as_ref()
                .context("no session")?
                .refresh_token
                .clone()
        };
        let mut result = self.exchange(&mine).await?;
        if result.is_err() {
            // Another Fleetcomms on this PC (a command beside the app window)
            // may have rotated the token: carry on with the one it saved.
            if let Some(disk) = store::load_session()?
                && disk.server == self.server
                && disk.refresh_token != mine
            {
                result = self.exchange(&disk.refresh_token).await?;
            }
        }
        match result {
            Ok(s) => self.adopt(s),
            Err(Rejected) => {
                store::clear_session()?;
                bail!("your session ended (signed out, or your access changed). Sign in again");
            }
        }
    }

    async fn exchange(&self, refresh_token: &str) -> Result<Result<SessionResponse, Rejected>> {
        let resp = self
            .http
            .post(self.url("/auth/refresh"))
            .json(&RefreshRequest {
                refresh_token: refresh_token.to_string(),
            })
            .send()
            .await?;
        if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
            return Ok(Err(Rejected));
        }
        Ok(Ok(Self::parse(resp).await?))
    }

    /// Store a fresh session from login, invite redemption or refresh.
    pub fn adopt(&mut self, s: SessionResponse) -> Result<()> {
        let session = Session {
            server: self.server.clone(),
            refresh_token: s.refresh_token,
            user: s.user,
        };
        store::save_session(&session)?;
        let mut a = self.auth.lock().expect("auth");
        a.access_token = Some(s.access_token);
        a.session = Some(session);
        Ok(())
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.server, path)
    }

    async fn parse<T: DeserializeOwned>(resp: reqwest::Response) -> Result<T> {
        let status = resp.status();
        if status.is_success() {
            return Ok(resp.json().await?);
        }
        let msg = resp
            .json::<ApiError>()
            .await
            .map(|e| e.error)
            .unwrap_or_else(|_| status.to_string());
        if status == reqwest::StatusCode::CONFLICT {
            return Err(Conflict(msg).into());
        }
        bail!("{msg}")
    }

    pub async fn post_public<B: Serialize, T: DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T> {
        Self::parse(self.http.post(self.url(path)).json(body).send().await?).await
    }

    async fn authed<T: DeserializeOwned>(
        &mut self,
        req: impl Fn(&reqwest::Client) -> reqwest::RequestBuilder,
    ) -> Result<T> {
        for attempt in 0..2 {
            let token = self.token()?;
            let resp = req(&self.http).bearer_auth(&token).send().await?;
            if resp.status() == reqwest::StatusCode::UNAUTHORIZED && attempt == 0 {
                self.refresh_after(&token).await?;
                continue;
            }
            return Self::parse(resp).await;
        }
        unreachable!()
    }

    /// Like `authed`, for calls that answer with an empty body.
    async fn authed_empty(
        &mut self,
        req: impl Fn(&reqwest::Client) -> reqwest::RequestBuilder,
    ) -> Result<()> {
        for attempt in 0..2 {
            let token = self.token()?;
            let resp = req(&self.http).bearer_auth(&token).send().await?;
            if resp.status() == reqwest::StatusCode::UNAUTHORIZED && attempt == 0 {
                self.refresh_after(&token).await?;
                continue;
            }
            if resp.status().is_success() {
                return Ok(());
            }
            return Self::parse(resp).await;
        }
        unreachable!()
    }

    pub async fn channels(&mut self) -> Result<Vec<Channel>> {
        let url = self.url("/channels");
        self.authed(|h| h.get(&url)).await
    }

    pub async fn voice_plan(&mut self, req: &VoicePlanRequest) -> Result<VoicePlan> {
        let url = self.url("/voice/plan");
        self.authed(|h| h.post(&url).json(req)).await
    }

    /// Where to open the events WebSocket, and a fresh access token for it.
    pub async fn events_endpoint(&mut self) -> Result<(String, String)> {
        // Any authenticated call refreshes an expired access token.
        let _: UserInfo = {
            let url = self.url("/me");
            self.authed(|h| h.get(&url)).await?
        };
        let ws = if let Some(rest) = self.server.strip_prefix("https://") {
            format!("wss://{rest}/events?mls=true")
        } else if let Some(rest) = self.server.strip_prefix("http://") {
            format!("ws://{rest}/events?mls=true")
        } else {
            bail!("unexpected server URL {}", self.server)
        };
        Ok((ws, self.token()?))
    }

    pub async fn roster(&mut self, channel_id: &str) -> Result<Roster> {
        let url = self.url(&format!("/channels/{channel_id}/roster"));
        self.authed(|h| h.get(&url)).await
    }

    pub async fn users(&mut self) -> Result<Vec<UserSummary>> {
        let url = self.url("/users");
        self.authed(|h| h.get(&url)).await
    }

    pub async fn assign(&mut self, channel_id: &str, user_id: &str, group_id: &str) -> Result<()> {
        let url = self.url(&format!("/channels/{channel_id}/assign"));
        let body = AssignRequest {
            user_id: user_id.into(),
            group_id: group_id.into(),
        };
        self.authed_empty(|h| h.post(&url).json(&body)).await
    }

    pub async fn unassign(&mut self, channel_id: &str, user_id: &str) -> Result<()> {
        let url = self.url(&format!("/channels/{channel_id}/members/{user_id}"));
        self.authed_empty(|h| h.delete(&url)).await
    }

    /// `what` is one of leads, commanders, mute, kick.
    pub async fn flag(
        &mut self,
        channel_id: &str,
        what: &str,
        user_id: &str,
        on: bool,
    ) -> Result<()> {
        let url = self.url(&format!("/channels/{channel_id}/{what}"));
        let body = UserFlagRequest {
            user_id: user_id.into(),
            on,
        };
        self.authed_empty(|h| h.post(&url).json(&body)).await
    }

    pub async fn update_group(
        &mut self,
        group_id: &str,
        req: &UpdateGroupRequest,
    ) -> Result<Group> {
        let url = self.url(&format!("/groups/{group_id}"));
        self.authed(|h| h.patch(&url).json(req)).await
    }

    pub async fn delete_group(&mut self, group_id: &str) -> Result<()> {
        let url = self.url(&format!("/groups/{group_id}"));
        self.authed_empty(|h| h.delete(&url)).await
    }

    pub async fn chat_rooms(&mut self) -> Result<Vec<ChatRoom>> {
        let url = self.url("/chat/rooms");
        self.authed(|h| h.get(&url)).await
    }

    pub async fn chat_history(
        &mut self,
        room: &str,
        limit: u32,
        pinned: bool,
    ) -> Result<Vec<ChatMessage>> {
        let url = self.url(&format!(
            "/chat/rooms/{room}/messages?limit={limit}&pinned={pinned}"
        ));
        let mut msgs: Vec<ChatMessage> = self.authed(|h| h.get(&url)).await?;
        self.open_messages(&mut msgs).await?;
        Ok(msgs)
    }

    /// Post a message, sealed with the room's key. Comes back opened.
    pub async fn chat_post(&mut self, room: &str, body: &str) -> Result<ChatMessage> {
        let url = self.url(&format!("/chat/rooms/{room}/messages"));
        for attempt in 0..2 {
            let e = self.room_keys(room).await?;
            let (sealed_body, sealed) = e.seal_text(room, body).context("no key")?;
            let req = PostMessageRequest {
                body: sealed_body,
                sealed: Some(sealed),
            };
            match self
                .authed::<ChatMessage>(|h| h.post(&url).json(&req))
                .await
            {
                Ok(mut m) => {
                    m.body = body.to_string();
                    return Ok(m);
                }
                // The key changed meanwhile: catch up and seal again.
                Err(err) if is_conflict(&err) && attempt == 0 => {
                    e.sync(self, &[room.to_string()]).await?;
                }
                Err(err) => return Err(err),
            }
        }
        unreachable!()
    }

    pub async fn chat_delete(&mut self, message: i64) -> Result<()> {
        let url = self.url(&format!("/chat/messages/{message}"));
        self.authed_empty(|h| h.delete(&url)).await
    }

    pub async fn chat_pin(&mut self, message: i64, on: bool) -> Result<()> {
        let url = self.url(&format!("/chat/messages/{message}/pin"));
        let req = PinRequest { on };
        self.authed_empty(|h| h.post(&url).json(&req)).await
    }

    pub async fn chat_update(
        &mut self,
        room: &str,
        req: &UpdateChatRoomRequest,
    ) -> Result<ChatRoom> {
        let url = self.url(&format!("/chat/rooms/{room}"));
        self.authed(|h| h.patch(&url).json(req)).await
    }

    pub async fn chat_mute(&mut self, room: &str, user_id: &str, minutes: u32) -> Result<()> {
        let url = self.url(&format!("/chat/rooms/{room}/mute"));
        let req = ChatMuteRequest {
            user_id: user_id.into(),
            minutes,
        };
        self.authed_empty(|h| h.post(&url).json(&req)).await
    }

    pub async fn chat_member(&mut self, room: &str, user_id: &str, on: bool) -> Result<()> {
        let url = self.url(&format!("/chat/rooms/{room}/members"));
        let req = ChatMemberRequest {
            user_id: user_id.into(),
            on,
        };
        self.authed_empty(|h| h.post(&url).json(&req)).await
    }

    pub async fn chat_adhoc(&mut self, name: &str, members: Vec<String>) -> Result<String> {
        let url = self.url("/chat/adhoc");
        let req = CreateAdhocRequest {
            name: name.into(),
            members,
        };
        self.authed(|h| h.post(&url).json(&req)).await
    }

    pub async fn chat_direct(&mut self, user_id: &str) -> Result<String> {
        let url = self.url("/chat/direct");
        let req = DirectRequest {
            user_id: user_id.into(),
        };
        self.authed(|h| h.post(&url).json(&req)).await
    }

    /// Post a picture (PNG, JPEG, GIF or WebP) with an optional caption,
    /// both sealed with the room's key.
    pub async fn chat_post_picture(
        &mut self,
        room: &str,
        bytes: Vec<u8>,
        caption: &str,
    ) -> Result<ChatMessage> {
        let mime =
            crate::e2ee::picture_type(&bytes).context("only PNG, JPEG, GIF and WebP pictures")?;
        for attempt in 0..2 {
            let e = self.room_keys(room).await?;
            let (sealed_bytes, sealed) = e.seal_picture(room, &bytes).context("no key")?;
            let mut url = url::Url::parse(&self.url(&format!("/chat/rooms/{room}/pictures")))?;
            {
                let mut q = url.query_pairs_mut();
                if !caption.is_empty() {
                    let (c, _) = e.seal_text(room, caption).context("no key")?;
                    q.append_pair("caption", &c);
                }
                q.append_pair("group", &sealed.group)
                    .append_pair("epoch", &sealed.epoch.to_string())
                    .append_pair("mime", mime);
            }
            let url = url.to_string();
            let sent = self
                .authed::<ChatMessage>(|h| {
                    h.post(&url)
                        .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
                        .body(sealed_bytes.clone())
                })
                .await;
            match sent {
                Ok(mut m) => {
                    m.body = caption.to_string();
                    return Ok(m);
                }
                Err(err) if is_conflict(&err) && attempt == 0 => {
                    e.sync(self, &[room.to_string()]).await?;
                }
                Err(err) => return Err(err),
            }
        }
        unreachable!()
    }

    /// A picture's bytes, opened if it was sealed.
    pub async fn chat_picture(&mut self, message: i64) -> Result<Vec<u8>> {
        let url = self.url(&format!("/chat/pictures/{message}"));
        for attempt in 0..2 {
            let token = self.token()?;
            let resp = self.http.get(&url).bearer_auth(&token).send().await?;
            if resp.status() == reqwest::StatusCode::UNAUTHORIZED && attempt == 0 {
                self.refresh_after(&token).await?;
                continue;
            }
            if !resp.status().is_success() {
                return Self::parse(resp).await;
            }
            let header = |name: &str| {
                resp.headers()
                    .get(name)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string)
            };
            let sealed = match (
                header("x-fleetcomms-room"),
                header("x-fleetcomms-group"),
                header("x-fleetcomms-epoch").and_then(|e| e.parse().ok()),
            ) {
                (Some(room), Some(group), Some(epoch)) => {
                    Some((room, mls::Sealed { group, epoch }))
                }
                _ => None,
            };
            let bytes = resp.bytes().await?.to_vec();
            let Some((room, sealed)) = sealed else {
                return Ok(bytes);
            };
            let e = self.e2ee()?;
            return match e.open_picture(&room, &sealed, &bytes) {
                Ok(b) => Ok(b),
                Err(_) => {
                    // Perhaps a key this device has not caught up on yet.
                    e.sync(self, std::slice::from_ref(&room)).await?;
                    e.open_picture(&room, &sealed, &bytes)
                }
            };
        }
        unreachable!()
    }

    // --- end-to-end encryption (see `crate::e2ee`) ---------------------------------

    pub async fn mls_key_packages(&mut self) -> Result<mls::KeyPackageCount> {
        let url = self.url("/mls/key-packages");
        self.authed(|h| h.get(&url)).await
    }

    pub async fn mls_upload(&mut self, key_packages: Vec<String>) -> Result<mls::KeyPackageCount> {
        let url = self.url("/mls/key-packages");
        let req = mls::KeyPackageUpload { key_packages };
        self.authed(|h| h.post(&url).json(&req)).await
    }

    pub async fn mls_status(&mut self, rooms: &[String]) -> Result<Vec<mls::MlsRoomState>> {
        let url = self.url("/mls/status");
        let req = mls::MlsStatusRequest {
            rooms: rooms.to_vec(),
        };
        self.authed(|h| h.post(&url).json(&req)).await
    }

    pub async fn mls_create(
        &mut self,
        room: &str,
        group: &str,
        group_info: &[u8],
    ) -> Result<mls::MlsRoomState> {
        let url = self.url(&format!("/mls/rooms/{}/create", enc(room)));
        let req = mls::MlsCreateRequest {
            group: group.into(),
            group_info: fleetcomms_proto::b64(group_info),
        };
        self.authed(|h| h.post(&url).json(&req)).await
    }

    pub async fn mls_request(&mut self, room: &str, rejoin: bool) -> Result<mls::MlsRoomState> {
        let url = self.url(&format!("/mls/rooms/{}/request?rejoin={rejoin}", enc(room)));
        self.authed(|h| h.post(&url)).await
    }

    pub async fn mls_pending(&mut self, room: &str) -> Result<mls::MlsPending> {
        let url = self.url(&format!("/mls/rooms/{}/pending", enc(room)));
        self.authed(|h| h.get(&url)).await
    }

    pub async fn mls_commit(
        &mut self,
        room: &str,
        req: &mls::MlsCommitRequest,
    ) -> Result<mls::MlsRoomState> {
        let url = self.url(&format!("/mls/rooms/{}/commit", enc(room)));
        self.authed(|h| h.post(&url).json(req)).await
    }

    pub async fn mls_commits(
        &mut self,
        room: &str,
        group: &str,
        since: u64,
    ) -> Result<Vec<mls::MlsCommitEntry>> {
        let url = self.url(&format!(
            "/mls/rooms/{}/commits?group={}&since={since}",
            enc(room),
            enc(group)
        ));
        self.authed(|h| h.get(&url)).await
    }

    pub async fn mls_welcomes(&mut self) -> Result<Vec<mls::MlsWelcome>> {
        let url = self.url("/mls/welcomes");
        self.authed(|h| h.get(&url)).await
    }

    pub async fn mls_drop_welcome(&mut self, id: i64) -> Result<()> {
        let url = self.url(&format!("/mls/welcomes/{id}"));
        self.authed_empty(|h| h.delete(&url)).await
    }

    /// Delete a chat's messages, or only its pictures; returns how many.
    pub async fn chat_clear(&mut self, room: &str, pictures_only: bool) -> Result<u64> {
        let url = self.url(&format!("/chat/rooms/{room}/clear"));
        let req = ClearChatRequest { pictures_only };
        self.authed(|h| h.post(&url).json(&req)).await
    }

    pub async fn update_channel(
        &mut self,
        channel_id: &str,
        req: &UpdateChannelRequest,
    ) -> Result<Channel> {
        let url = self.url(&format!("/channels/{channel_id}"));
        self.authed(|h| h.patch(&url).json(req)).await
    }

    pub async fn set_away(&mut self, away: bool) -> Result<()> {
        let url = self.url("/me/status");
        let req = StatusRequest { away };
        self.authed_empty(|h| h.put(&url).json(&req)).await
    }

    pub async fn templates(&mut self) -> Result<Vec<Template>> {
        let url = self.url("/templates");
        self.authed(|h| h.get(&url)).await
    }

    pub async fn save_template(&mut self, req: &CreateTemplateRequest) -> Result<Template> {
        let url = self.url("/templates");
        self.authed(|h| h.post(&url).json(req)).await
    }

    pub async fn apply_template(
        &mut self,
        channel_id: &str,
        template_id: &str,
    ) -> Result<Vec<Group>> {
        let url = self.url(&format!("/channels/{channel_id}/apply-template"));
        let body = ApplyTemplateRequest {
            template_id: template_id.into(),
        };
        self.authed(|h| h.post(&url).json(&body)).await
    }

    pub async fn create_invite(&mut self, role: AppRole, hours: u32) -> Result<InviteResponse> {
        let url = self.url("/invites");
        let body = CreateInviteRequest {
            role,
            expires_in_hours: Some(hours),
        };
        self.authed(|h| h.post(&url).json(&body)).await
    }

    pub async fn create_channel(&mut self, name: &str) -> Result<Channel> {
        let url = self.url("/channels");
        let body = CreateChannelRequest { name: name.into() };
        self.authed(|h| h.post(&url).json(&body)).await
    }

    pub async fn create_group(
        &mut self,
        channel_id: &str,
        name: &str,
        guests_may_talk: bool,
        kind: GroupKind,
    ) -> Result<Group> {
        let url = self.url(&format!("/channels/{channel_id}/groups"));
        let body = CreateGroupRequest {
            name: name.into(),
            guests_may_talk,
            kind,
        };
        self.authed(|h| h.post(&url).json(&body)).await
    }

    /// End this device's session on the server and forget it here. Returns
    /// `true` only when the server confirmed the revocation; `false` when the
    /// server no longer accepts the session at all (it was revoked or the
    /// account was removed), so there is nothing left to end from this device.
    pub async fn logout(&mut self) -> Result<bool> {
        let url = self.url("/auth/logout");
        for attempt in 0..2 {
            let token = self.token()?;
            let resp = self.http.post(&url).bearer_auth(&token).send().await?;
            if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
                if attempt == 0 {
                    // The access token may just have expired: get a fresh one and retry.
                    match self.refresh_after(&token).await {
                        Ok(()) => continue,
                        // refresh() forgets the session when the server rejects it.
                        Err(_) if store::load_session()?.is_none() => return Ok(false),
                        Err(e) => return Err(e),
                    }
                }
                bail!("the server rejected a freshly refreshed session during sign-out");
            }
            if !resp.status().is_success() {
                bail!("the server did not confirm sign-out ({})", resp.status());
            }
            store::clear_session()?;
            return Ok(true);
        }
        unreachable!("logout returns from inside the loop")
    }
}

/// A path segment or query value, percent-encoded.
fn enc(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}
