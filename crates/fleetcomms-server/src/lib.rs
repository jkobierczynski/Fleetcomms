//! Fleetcomms org server.
//!
//! Discord proves who someone is; this server decides what they may do, issues
//! its own session tokens, and mints short-lived LiveKit tokens per voice group.

pub mod auth;
pub mod bot;
pub mod config;
pub mod db;
pub mod discord;
pub mod error;
pub mod routes;
pub mod voice;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// One lock per Discord user, so membership checks for the same person (bot
/// events, refreshes, logins) never interleave.
type UserLocks = Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>;

#[derive(Clone)]
pub struct AppState {
    pub cfg: Arc<config::Config>,
    pub db: db::Db,
    pub discord: discord::Discord,
    pub voice: voice::Voice,
    pub tokens: auth::TokenKeys,
    locks: UserLocks,
}

impl AppState {
    pub async fn new(cfg: config::Config) -> anyhow::Result<Self> {
        let db = db::connect(&cfg.database_url).await?;
        let discord = discord::Discord::new(cfg.discord.clone(), cfg.redirect_uri());
        let voice = voice::Voice::new(cfg.livekit.clone(), &cfg.livekit_api_url());
        let tokens = auth::TokenKeys::new(&cfg.token_secret, cfg.access_token_ttl_secs);
        Ok(Self {
            cfg: Arc::new(cfg),
            db,
            discord,
            voice,
            tokens,
            locks: Default::default(),
        })
    }

    pub fn user_lock(&self, discord_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.locks.lock().expect("lock poisoned");
        locks.entry(discord_id.to_string()).or_default().clone()
    }
}
