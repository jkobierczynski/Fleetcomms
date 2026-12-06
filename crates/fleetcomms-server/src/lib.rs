//! Fleetcomms org server.
//!
//! Discord proves who someone is; this server decides what they may do, issues
//! its own session tokens, and mints short-lived LiveKit tokens per voice group.

pub mod auth;
pub mod bot;
pub mod chat;
pub mod config;
pub mod db;
pub mod discord;
pub mod error;
pub mod plan;
pub mod routes;
pub mod voice;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// One lock per Discord user, so membership checks for the same person (bot
/// events, refreshes, logins) never interleave.
type UserLocks = Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>;

/// Who an event is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Audience {
    All,
    User(String),
    /// Everyone who can read this chat room (checked per connection).
    Room(String),
}

#[derive(Clone)]
pub struct AppState {
    pub cfg: Arc<config::Config>,
    pub db: db::Db,
    pub discord: discord::Discord,
    pub voice: voice::Voice,
    pub tokens: auth::TokenKeys,
    /// Pushed to connected clients over `GET /events`.
    pub events: tokio::sync::broadcast::Sender<(Audience, fleetcomms_proto::ServerEvent)>,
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
            events: tokio::sync::broadcast::channel(256).0,
            locks: Default::default(),
        })
    }

    /// Tell connected clients (one user, or everyone) about a change.
    pub fn notify(&self, to: Option<&str>, event: fleetcomms_proto::ServerEvent) {
        let audience = match to {
            Some(u) => Audience::User(u.to_string()),
            None => Audience::All,
        };
        self.send(audience, event);
    }

    pub fn send(&self, audience: Audience, event: fleetcomms_proto::ServerEvent) {
        // No receivers just means nobody is connected.
        let _ = self.events.send((audience, event));
    }

    /// Everyone with this channel open should ask for a new plan.
    pub fn plan_changed(&self, channel_id: &str) {
        self.notify(
            None,
            fleetcomms_proto::ServerEvent::PlanChanged {
                channel_id: channel_id.to_string(),
            },
        );
    }

    pub fn user_lock(&self, discord_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.locks.lock().expect("lock poisoned");
        locks.entry(discord_id.to_string()).or_default().clone()
    }
}
