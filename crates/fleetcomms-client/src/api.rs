//! Client for the org server API. Refreshes the session as needed and keeps
//! the rotated refresh token on disk.

use crate::store::{self, Session};
use anyhow::{Context, Result, bail};
use fleetcomms_proto::*;
use serde::Serialize;
use serde::de::DeserializeOwned;

pub struct Api {
    http: reqwest::Client,
    server: String,
    access_token: Option<String>,
    session: Option<Session>,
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
            access_token: None,
            session: None,
        })
    }

    /// Resume the saved session, refreshing it so roles are current.
    pub async fn resume() -> Result<Self> {
        let Some(session) = store::load_session()? else {
            bail!("not signed in: run `fleetcomms login --server <url>` first");
        };
        let mut api = Api::new(&session.server)?;
        api.session = Some(session);
        api.refresh().await?;
        Ok(api)
    }

    pub fn server(&self) -> &str {
        &self.server
    }

    pub fn user(&self) -> Option<&UserInfo> {
        self.session.as_ref().map(|s| &s.user)
    }

    async fn refresh(&mut self) -> Result<()> {
        let refresh_token = self
            .session
            .as_ref()
            .context("no session")?
            .refresh_token
            .clone();
        let resp = self
            .http
            .post(self.url("/auth/refresh"))
            .json(&RefreshRequest { refresh_token })
            .send()
            .await?;
        if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
            store::clear_session()?;
            bail!(
                "your session ended (signed out, or your access changed). Run `fleetcomms login` again"
            );
        }
        let s: SessionResponse = Self::parse(resp).await?;
        self.adopt(s)
    }

    /// Store a fresh session from login, invite redemption or refresh.
    pub fn adopt(&mut self, s: SessionResponse) -> Result<()> {
        let session = Session {
            server: self.server.clone(),
            refresh_token: s.refresh_token,
            user: s.user,
        };
        store::save_session(&session)?;
        self.access_token = Some(s.access_token);
        self.session = Some(session);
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
            let token = self.access_token.clone().context("not signed in")?;
            let resp = req(&self.http).bearer_auth(token).send().await?;
            if resp.status() == reqwest::StatusCode::UNAUTHORIZED && attempt == 0 {
                self.refresh().await?;
                continue;
            }
            return Self::parse(resp).await;
        }
        unreachable!()
    }

    pub async fn channels(&mut self) -> Result<Vec<Channel>> {
        let url = self.url("/channels");
        self.authed(|h| h.get(&url)).await
    }

    pub async fn voice_token(
        &mut self,
        group_id: &str,
        listen_only: bool,
    ) -> Result<VoiceTokenResponse> {
        let url = self.url("/voice/token");
        let body = VoiceTokenRequest {
            group_id: group_id.into(),
            listen_only,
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
    ) -> Result<Group> {
        let url = self.url(&format!("/channels/{channel_id}/groups"));
        let body = CreateGroupRequest {
            name: name.into(),
            guests_may_talk,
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
            let token = self.access_token.clone().context("not signed in")?;
            let resp = self.http.post(&url).bearer_auth(token).send().await?;
            if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
                if attempt == 0 {
                    // The access token may just have expired: get a fresh one and retry.
                    match self.refresh().await {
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
