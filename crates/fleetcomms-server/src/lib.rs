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
pub mod limits;
pub mod mls;
pub mod plan;
pub mod recheck;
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
    /// These users, on connections that run end-to-end encryption.
    Users(Vec<String>),
}

/// Connections per user that run end-to-end encryption (`/events?mls=true`).
type Online = Arc<Mutex<HashMap<String, usize>>>;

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
    online: Online,
    /// Rate-limit buckets (see `limits`).
    pub buckets: limits::Buckets,
    /// Live-update connections per account.
    sockets: Online,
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
            online: Default::default(),
            buckets: Default::default(),
            sockets: Default::default(),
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

    /// Does this user have a connection that runs end-to-end encryption?
    pub fn mls_online(&self, user_id: &str) -> bool {
        self.online
            .lock()
            .expect("lock poisoned")
            .get(user_id)
            .is_some_and(|n| *n > 0)
    }

    /// Count a connection that runs end-to-end encryption while the guard lives.
    pub fn mls_connected(&self, user_id: &str) -> OnlineGuard {
        *self
            .online
            .lock()
            .expect("lock poisoned")
            .entry(user_id.to_string())
            .or_default() += 1;
        OnlineGuard {
            online: self.online.clone(),
            user_id: user_id.to_string(),
        }
    }

    /// Count a live-update connection; `None` when the account already has
    /// as many as `limits.sockets_per_account`.
    pub fn socket_opened(&self, user_id: &str) -> Option<OnlineGuard> {
        let mut map = self.sockets.lock().expect("lock poisoned");
        let n = map.entry(user_id.to_string()).or_default();
        if *n >= self.cfg.limits.sockets_per_account {
            return None;
        }
        *n += 1;
        Some(OnlineGuard {
            online: self.sockets.clone(),
            user_id: user_id.to_string(),
        })
    }

    pub fn user_lock(&self, discord_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.locks.lock().expect("lock poisoned");
        locks.entry(discord_id.to_string()).or_default().clone()
    }
}

pub struct OnlineGuard {
    online: Online,
    user_id: String,
}

impl Drop for OnlineGuard {
    fn drop(&mut self) {
        let mut online = self.online.lock().expect("lock poisoned");
        if let Some(n) = online.get_mut(&self.user_id) {
            *n -= 1;
            if *n == 0 {
                online.remove(&self.user_id);
            }
        }
    }
}
