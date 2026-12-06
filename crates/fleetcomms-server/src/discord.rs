//! Discord OAuth2 and guild membership lookups.
//!
//! Discord only proves who someone is and which roles they hold in the org guild;
//! the org server decides what that means.

use crate::config::DiscordConfig;
use anyhow::{Context, Result, bail};
use serde::Deserialize;

const API: &str = "https://discord.com/api/v10";
const AUTHORIZE: &str = "https://discord.com/oauth2/authorize";

/// The guild member as Discord returns it (only the fields we use).
#[derive(Debug, Clone, Deserialize)]
pub struct GuildMember {
    pub user: Option<DiscordUser>,
    pub nick: Option<String>,
    #[serde(default)]
    pub roles: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DiscordUser {
    pub id: String,
    pub username: String,
    pub global_name: Option<String>,
}

impl GuildMember {
    /// The name shown in the roster: guild nickname, then global name, then username.
    pub fn display_name(&self) -> String {
        self.nick
            .clone()
            .or_else(|| self.user.as_ref().and_then(|u| u.global_name.clone()))
            .or_else(|| self.user.as_ref().map(|u| u.username.clone()))
            .unwrap_or_else(|| "unknown".into())
    }
}

/// Result of looking up a member.
#[derive(Debug)]
pub enum Membership {
    Member(GuildMember),
    /// Discord says this user is not in the guild.
    NotMember,
}

#[derive(Clone)]
pub struct Discord {
    http: reqwest::Client,
    cfg: DiscordConfig,
    redirect_uri: String,
    api_base: String,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
}

impl Discord {
    pub fn new(cfg: DiscordConfig, redirect_uri: String) -> Self {
        Self {
            http: reqwest::Client::builder()
                .user_agent("Fleetcomms (https://github.com/jkobierczynski/fleetcomms, 0.1)")
                .timeout(std::time::Duration::from_secs(10))
                .build()
                .expect("reqwest client"),
            cfg,
            redirect_uri,
            api_base: API.to_string(),
        }
    }

    /// Point at a different API base (tests use a fake Discord).
    pub fn with_api_base(mut self, base: impl Into<String>) -> Self {
        self.api_base = base.into();
        self
    }

    pub fn config(&self) -> &DiscordConfig {
        &self.cfg
    }

    pub fn has_bot(&self) -> bool {
        !self.cfg.bot_token.is_empty()
    }

    /// The consent URL: scopes `identify` and `guilds.members.read` only.
    pub fn authorize_url(&self, state: &str) -> String {
        let mut u = url::Url::parse(AUTHORIZE).expect("static url");
        u.query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", &self.cfg.client_id)
            .append_pair("scope", "identify guilds.members.read")
            .append_pair("redirect_uri", &self.redirect_uri)
            .append_pair("state", state)
            .append_pair("prompt", "none");
        u.into()
    }

    /// Exchange the authorization code for a user access token.
    pub async fn exchange_code(&self, code: &str) -> Result<String> {
        let resp = self
            .http
            .post(format!("{}/oauth2/token", self.api_base))
            .basic_auth(&self.cfg.client_id, Some(&self.cfg.client_secret))
            .form(&[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("redirect_uri", &self.redirect_uri),
            ])
            .send()
            .await
            .context("contacting Discord")?;
        if !resp.status().is_success() {
            bail!("Discord token exchange failed: {}", resp.status());
        }
        Ok(resp.json::<TokenResponse>().await?.access_token)
    }

    /// The logged-in user's member object in the org guild, using their own token.
    pub async fn member_with_user_token(&self, user_token: &str) -> Result<Membership> {
        let resp = self
            .http
            .get(format!(
                "{}/users/@me/guilds/{}/member",
                self.api_base, self.cfg.guild_id
            ))
            .bearer_auth(user_token)
            .send()
            .await
            .context("contacting Discord")?;
        Self::membership(resp).await
    }

    /// A member's current roles, using the bot token (for refresh-time re-checks).
    pub async fn member_with_bot(&self, user_id: &str) -> Result<Membership> {
        if !self.has_bot() {
            bail!("no bot token configured");
        }
        let resp = self
            .http
            .get(format!(
                "{}/guilds/{}/members/{}",
                self.api_base, self.cfg.guild_id, user_id
            ))
            .header("Authorization", format!("Bot {}", self.cfg.bot_token))
            .send()
            .await
            .context("contacting Discord")?;
        Self::membership(resp).await
    }

    async fn membership(resp: reqwest::Response) -> Result<Membership> {
        match resp.status() {
            s if s.is_success() => Ok(Membership::Member(resp.json().await?)),
            // 404 Unknown Member / Unknown Guild for the user: not in the guild.
            reqwest::StatusCode::NOT_FOUND => Ok(Membership::NotMember),
            s => bail!("Discord member lookup failed: {s}"),
        }
    }
}
