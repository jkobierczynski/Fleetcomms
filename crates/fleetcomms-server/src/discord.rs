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

const UNKNOWN_GUILD: u64 = 10004;
const UNKNOWN_MEMBER: u64 = 10007;

#[derive(Deserialize)]
struct DiscordError {
    #[serde(default)]
    code: u64,
}

/// A Discord user's OAuth tokens.
#[derive(Debug, Clone, serde::Serialize, Deserialize)]
pub struct UserTokens {
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    /// Seconds the access token lasts (Discord: about a week).
    #[serde(default = "a_day")]
    pub expires_in: u64,
}

fn a_day() -> u64 {
    86_400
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

    /// Exchange the authorization code for the user's tokens.
    pub async fn exchange_code(&self, code: &str) -> Result<UserTokens> {
        self.token(&[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", &self.redirect_uri),
        ])
        .await
    }

    /// New tokens for a user whose access token ran out.
    pub async fn refresh_user_token(&self, refresh_token: &str) -> Result<UserTokens> {
        self.token(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
        ])
        .await
    }

    async fn token(&self, form: &[(&str, &str)]) -> Result<UserTokens> {
        let resp = self
            .http
            .post(format!("{}/oauth2/token", self.api_base))
            .basic_auth(&self.cfg.client_id, Some(&self.cfg.client_secret))
            .form(form)
            .send()
            .await
            .context("contacting Discord")?;
        if !resp.status().is_success() {
            bail!("Discord token request failed: {}", resp.status());
        }
        Ok(resp.json::<UserTokens>().await?)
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
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            // With the user's own token, a guild they are not in is "Unknown Guild".
            let code = resp
                .json::<DiscordError>()
                .await
                .map(|e| e.code)
                .unwrap_or(0);
            return match code {
                UNKNOWN_GUILD | UNKNOWN_MEMBER => Ok(Membership::NotMember),
                _ => bail!("Discord member lookup failed: 404 (code {code})"),
            };
        }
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
        let status = resp.status();
        if status.is_success() {
            return Ok(Membership::Member(resp.json().await?));
        }
        let code = resp
            .json::<DiscordError>()
            .await
            .map(|e| e.code)
            .unwrap_or(0);
        // Only "Unknown Member" (10007) proves someone is not in the guild. "Unknown
        // Guild" (10004) means our guild id or bot setup is wrong: that must not
        // look like every member leaving. For the user-token endpoint Discord
        // answers a non-member with Unknown Guild, since they cannot see it.
        match (status, code) {
            (reqwest::StatusCode::NOT_FOUND, UNKNOWN_MEMBER) => Ok(Membership::NotMember),
            _ => bail!("Discord member lookup failed: {status} (code {code})"),
        }
    }
}
