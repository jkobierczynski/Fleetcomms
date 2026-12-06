//! Client for the org server API. Refreshes the session as needed and keeps
//! the rotated refresh token on disk.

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
}

/// The server refused the refresh token.
struct Rejected;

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
            format!("wss://{rest}/events")
        } else if let Some(rest) = self.server.strip_prefix("http://") {
            format!("ws://{rest}/events")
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
        self.authed(|h| h.get(&url)).await
    }

    pub async fn chat_post(&mut self, room: &str, body: &str) -> Result<ChatMessage> {
        let url = self.url(&format!("/chat/rooms/{room}/messages"));
        let req = PostMessageRequest { body: body.into() };
        self.authed(|h| h.post(&url).json(&req)).await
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

    /// Post a picture (PNG, JPEG, GIF or WebP) with an optional caption.
    pub async fn chat_post_picture(
        &mut self,
        room: &str,
        bytes: Vec<u8>,
        caption: &str,
    ) -> Result<ChatMessage> {
        let mut url = url::Url::parse(&self.url(&format!("/chat/rooms/{room}/pictures")))?;
        if !caption.is_empty() {
            url.query_pairs_mut().append_pair("caption", caption);
        }
        let url = url.to_string();
        self.authed(|h| {
            h.post(&url)
                .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
                .body(bytes.clone())
        })
        .await
    }

    /// A picture's bytes.
    pub async fn chat_picture(&mut self, message: i64) -> Result<Vec<u8>> {
        let url = self.url(&format!("/chat/pictures/{message}"));
        for attempt in 0..2 {
            let token = self.token()?;
            let resp = self.http.get(&url).bearer_auth(&token).send().await?;
            if resp.status() == reqwest::StatusCode::UNAUTHORIZED && attempt == 0 {
                self.refresh_after(&token).await?;
                continue;
            }
            if resp.status().is_success() {
                return Ok(resp.bytes().await?.to_vec());
            }
            return Self::parse(resp).await;
        }
        unreachable!()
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
