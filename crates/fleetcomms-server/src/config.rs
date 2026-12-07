//! Server configuration, loaded from a TOML file with secrets overridable
//! from the environment (so they never need to sit in the file on the VPS).

use anyhow::{Context, Result, bail};
use fleetcomms_proto::AppRole;
use serde::Deserialize;
use std::path::Path;

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    /// Public base URL of this server, e.g. `https://comms.example.org`.
    /// Used to build the Discord OAuth redirect URI.
    pub public_url: String,
    /// Address to listen on, e.g. `0.0.0.0:8080`.
    #[serde(default = "default_bind")]
    pub bind: String,
    /// SQLite URL, e.g. `sqlite:///data/fleetcomms.db`.
    #[serde(default = "default_database")]
    pub database_url: String,
    /// Secret used to sign org access tokens. Env: `FLEETCOMMS_TOKEN_SECRET`.
    #[serde(default)]
    pub token_secret: String,
    /// Lifetime of org access tokens in seconds.
    #[serde(default = "default_access_ttl")]
    pub access_token_ttl_secs: u64,
    /// Lifetime of refresh tokens in days.
    #[serde(default = "default_refresh_ttl")]
    pub refresh_token_ttl_days: u64,
    pub discord: DiscordConfig,
    pub livekit: LiveKitConfig,
    /// Abuse limits (`[limits]`); defaults apply when left out.
    #[serde(default)]
    pub limits: crate::limits::Limits,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DiscordConfig {
    pub client_id: String,
    /// Env: `FLEETCOMMS_DISCORD_CLIENT_SECRET`.
    #[serde(default)]
    pub client_secret: String,
    /// Bot token for the membership bot and role re-checks on refresh.
    /// Env: `FLEETCOMMS_DISCORD_BOT_TOKEN`. Without it, roles are only read at login
    /// and nobody is removed when they leave the Discord server.
    #[serde(default)]
    pub bot_token: String,
    /// The org's Discord server (guild) id.
    pub guild_id: String,
    /// App role for guild members who hold none of the mapped roles.
    /// Leave unset to refuse them.
    #[serde(default)]
    pub unmapped_role: Option<AppRole>,
    /// Discord role id to app role. A member gets the highest role that matches.
    #[serde(default)]
    pub roles: Vec<RoleMapping>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RoleMapping {
    /// Discord role id (snowflake). Find it with Developer Mode, right-click role, Copy ID.
    pub discord_role_id: String,
    /// Optional label to keep the file readable, e.g. "Officer".
    #[serde(default)]
    pub name: Option<String>,
    pub app_role: AppRole,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LiveKitConfig {
    /// URL clients connect to, e.g. `wss://livekit.example.org`.
    pub url: String,
    /// URL this server uses for the LiveKit server API (defaults to `url`).
    #[serde(default)]
    pub api_url: Option<String>,
    pub api_key: String,
    /// Env: `FLEETCOMMS_LIVEKIT_API_SECRET`.
    #[serde(default)]
    pub api_secret: String,
    /// Lifetime of LiveKit join tokens in seconds.
    #[serde(default = "default_voice_ttl")]
    pub token_ttl_secs: u64,
}

fn default_bind() -> String {
    "0.0.0.0:8080".into()
}
fn default_database() -> String {
    "sqlite://fleetcomms.db".into()
}
fn default_access_ttl() -> u64 {
    600
}
fn default_refresh_ttl() -> u64 {
    30
}
fn default_voice_ttl() -> u64 {
    120
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading config {}", path.display()))?;
        let mut cfg: Config = toml::from_str(&text).context("parsing config")?;
        cfg.apply_env();
        cfg.validate()?;
        Ok(cfg)
    }

    fn apply_env(&mut self) {
        let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        if let Some(v) = env("FLEETCOMMS_TOKEN_SECRET") {
            self.token_secret = v;
        }
        if let Some(v) = env("FLEETCOMMS_DISCORD_CLIENT_SECRET") {
            self.discord.client_secret = v;
        }
        if let Some(v) = env("FLEETCOMMS_DISCORD_BOT_TOKEN") {
            self.discord.bot_token = v;
        }
        if let Some(v) = env("FLEETCOMMS_LIVEKIT_API_SECRET") {
            self.livekit.api_secret = v;
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self.token_secret.len() < 32 {
            bail!("token_secret must be at least 32 characters (set FLEETCOMMS_TOKEN_SECRET)");
        }
        if self.discord.client_secret.is_empty() {
            bail!("discord.client_secret is not set (set FLEETCOMMS_DISCORD_CLIENT_SECRET)");
        }
        if self.livekit.api_secret.is_empty() {
            bail!("livekit.api_secret is not set (set FLEETCOMMS_LIVEKIT_API_SECRET)");
        }
        url::Url::parse(&self.public_url).context("public_url is not a valid URL")?;
        Ok(())
    }

    pub fn redirect_uri(&self) -> String {
        format!(
            "{}/auth/discord/callback",
            self.public_url.trim_end_matches('/')
        )
    }

    pub fn livekit_api_url(&self) -> String {
        let u = self.livekit.api_url.as_deref().unwrap_or(&self.livekit.url);
        // The server API speaks HTTP(S); accept a ws(s) URL for convenience.
        if let Some(rest) = u.strip_prefix("wss://") {
            format!("https://{rest}")
        } else if let Some(rest) = u.strip_prefix("ws://") {
            format!("http://{rest}")
        } else {
            u.to_string()
        }
    }
}

impl DiscordConfig {
    /// Map a member's Discord role ids onto an app role.
    /// Returns `None` when the member has no mapped role and `unmapped_role` is unset.
    pub fn map_roles<S: AsRef<str>>(&self, member_roles: &[S]) -> Option<AppRole> {
        self.roles
            .iter()
            .filter(|m| member_roles.iter().any(|r| r.as_ref() == m.discord_role_id))
            .map(|m| m.app_role)
            .max()
            .or(self.unmapped_role)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn discord(unmapped: Option<AppRole>) -> DiscordConfig {
        DiscordConfig {
            client_id: "1".into(),
            client_secret: "s".into(),
            bot_token: String::new(),
            guild_id: "g".into(),
            unmapped_role: unmapped,
            roles: vec![
                RoleMapping {
                    discord_role_id: "10".into(),
                    name: None,
                    app_role: AppRole::OrgAdmin,
                },
                RoleMapping {
                    discord_role_id: "20".into(),
                    name: None,
                    app_role: AppRole::FleetCommand,
                },
                RoleMapping {
                    discord_role_id: "30".into(),
                    name: None,
                    app_role: AppRole::Member,
                },
                RoleMapping {
                    discord_role_id: "40".into(),
                    name: None,
                    app_role: AppRole::Guest,
                },
            ],
        }
    }

    #[test]
    fn highest_mapped_role_wins() {
        let d = discord(None);
        assert_eq!(d.map_roles(&["30", "20"]), Some(AppRole::FleetCommand));
        assert_eq!(d.map_roles(&["40"]), Some(AppRole::Guest));
        assert_eq!(d.map_roles(&["40", "10", "99"]), Some(AppRole::OrgAdmin));
    }

    #[test]
    fn unmapped_members_fall_back_or_are_refused() {
        assert_eq!(discord(None).map_roles(&["99"]), None);
        assert_eq!(
            discord(Some(AppRole::Guest)).map_roles(&["99"]),
            Some(AppRole::Guest)
        );
        assert_eq!(discord(None).map_roles::<&str>(&[]), None);
    }

    #[test]
    fn example_config_parses() {
        let text = include_str!("../../../deploy/fleetcomms.example.toml");
        let mut cfg: Config = toml::from_str(text).unwrap();
        cfg.token_secret = "x".repeat(32);
        cfg.discord.client_secret = "s".into();
        cfg.livekit.api_secret = "s".into();
        cfg.validate().unwrap();
        assert_eq!(cfg.livekit_api_url(), "http://127.0.0.1:7880");
    }
}
