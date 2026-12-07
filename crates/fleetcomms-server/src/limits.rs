//! Abuse limits: token buckets per client address for sign-in endpoints and
//! per account for everything else, with tighter buckets for chat posts and
//! pictures. Over the limit, the answer is 429 with `Retry-After`.
//!
//! Behind a reverse proxy every request comes from the proxy's address; set
//! `trust_forwarded_for` so the client address is taken from the last entry
//! of `X-Forwarded-For` (the one the proxy added), and only for requests that
//! come from this machine.

use crate::AppState;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Requests per minute (refill) and burst, per bucket. `[limits]` in the
/// config file; the defaults suit an org of a few hundred people.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Limits {
    /// Sign-in, refresh and invite endpoints, per client address.
    pub auth_per_minute: u32,
    pub auth_burst: u32,
    /// Everything else, per account.
    pub api_per_minute: u32,
    pub api_burst: u32,
    /// Chat messages, per account.
    pub chat_per_minute: u32,
    pub chat_burst: u32,
    /// Pictures, per account.
    pub pictures_per_minute: u32,
    pub pictures_burst: u32,
    /// Live-update connections open at once, per account.
    pub sockets_per_account: usize,
    /// Take the client address from `X-Forwarded-For` (behind Caddy).
    pub trust_forwarded_for: bool,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            auth_per_minute: 20,
            auth_burst: 30,
            api_per_minute: 600,
            api_burst: 300,
            chat_per_minute: 30,
            chat_burst: 20,
            pictures_per_minute: 4,
            pictures_burst: 5,
            sockets_per_account: 8,
            trust_forwarded_for: false,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Kind {
    Auth,
    Api,
    Chat,
    Pictures,
}

struct Bucket {
    tokens: f64,
    at: Instant,
}

/// All buckets, keyed by kind and client (address or account).
#[derive(Clone, Default)]
pub struct Buckets(Arc<Mutex<HashMap<(Kind, String), Bucket>>>);

impl Buckets {
    /// Take one token; `Err(seconds to wait)` when the bucket is empty.
    fn take(&self, kind: Kind, who: &str, per_minute: u32, burst: u32) -> Result<(), u64> {
        let rate = f64::from(per_minute.max(1)) / 60.0;
        let burst = f64::from(burst.max(1));
        let now = Instant::now();
        let mut map = self.0.lock().expect("limits");
        if map.len() > 100_000 {
            // Forget full buckets (idle clients) so the map stays small.
            map.retain(|_, b| b.tokens + now.duration_since(b.at).as_secs_f64() * rate < burst);
        }
        let b = map.entry((kind, who.to_string())).or_insert(Bucket {
            tokens: burst,
            at: now,
        });
        b.tokens = (b.tokens + now.duration_since(b.at).as_secs_f64() * rate).min(burst);
        b.at = now;
        if b.tokens >= 1.0 {
            b.tokens -= 1.0;
            Ok(())
        } else {
            Err(((1.0 - b.tokens) / rate).ceil() as u64)
        }
    }
}

/// The client's address: the proxy's last `X-Forwarded-For` entry when
/// trusted and the request came from this machine, else the peer.
fn client_ip(limits: &Limits, peer: Option<SocketAddr>, headers: &HeaderMap) -> String {
    let peer_ip = peer.map(|p| p.ip());
    if limits.trust_forwarded_for
        && peer_ip.is_none_or(|ip| ip.is_loopback())
        && let Some(ip) = headers
            .get_all("x-forwarded-for")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(','))
            .filter_map(|s| s.trim().parse::<IpAddr>().ok())
            .next_back()
    {
        return ip.to_string();
    }
    peer_ip.map_or_else(|| "unknown".into(), |ip| ip.to_string())
}

fn too_many(wait: u64) -> Response {
    let mut resp = (
        StatusCode::TOO_MANY_REQUESTS,
        axum::Json(fleetcomms_proto::ApiError {
            error: format!("too many requests: try again in {wait} s"),
        }),
    )
        .into_response();
    if let Ok(v) = HeaderValue::from_str(&wait.to_string()) {
        resp.headers_mut().insert(header::RETRY_AFTER, v);
    }
    resp
}

/// The middleware.
pub async fn limit(State(s): State<AppState>, req: Request, next: Next) -> Response {
    let l = &s.cfg.limits;
    let path = req.uri().path();
    let checks: Vec<(Kind, String, u32, u32)> = if path.starts_with("/auth/") {
        let peer = req
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|c| c.0);
        let ip = client_ip(l, peer, req.headers());
        vec![(Kind::Auth, ip, l.auth_per_minute, l.auth_burst)]
    } else if path == "/healthz" || path == "/livekit/webhook" {
        // Health checks; LiveKit's signed webhooks.
        Vec::new()
    } else {
        // Per account; requests without a valid token are refused by the
        // handler anyway, but still count against their address.
        let who = req
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .and_then(|t| s.tokens.verify(t).ok())
            .map(|c| c.sub);
        let who = match who {
            Some(u) => u,
            None => {
                let peer = req
                    .extensions()
                    .get::<ConnectInfo<SocketAddr>>()
                    .map(|c| c.0);
                format!("ip:{}", client_ip(l, peer, req.headers()))
            }
        };
        let mut v = vec![(Kind::Api, who.clone(), l.api_per_minute, l.api_burst)];
        if req.method() == Method::POST && path.starts_with("/chat/rooms/") {
            if path.ends_with("/messages") {
                v.push((Kind::Chat, who, l.chat_per_minute, l.chat_burst));
            } else if path.ends_with("/pictures") {
                v.push((Kind::Pictures, who, l.pictures_per_minute, l.pictures_burst));
            }
        }
        v
    };
    for (kind, who, per_minute, burst) in checks {
        if let Err(wait) = s.buckets.take(kind, &who, per_minute, burst) {
            tracing::info!(?kind, who, "rate limited");
            return too_many(wait);
        }
    }
    next.run(req).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buckets_refuse_past_the_burst() {
        let b = Buckets::default();
        for _ in 0..3 {
            b.take(Kind::Chat, "ann", 60, 3).unwrap();
        }
        let wait = b.take(Kind::Chat, "ann", 60, 3).unwrap_err();
        assert!(wait >= 1);
        // Other people and other kinds have their own buckets.
        b.take(Kind::Chat, "ben", 60, 3).unwrap();
        b.take(Kind::Api, "ann", 60, 3).unwrap();
    }

    #[test]
    fn forwarded_for_only_when_trusted_and_local() {
        let mut h = HeaderMap::new();
        h.insert("x-forwarded-for", "1.1.1.1, 2.2.2.2".parse().unwrap());
        let local: SocketAddr = "127.0.0.1:5000".parse().unwrap();
        let remote: SocketAddr = "9.9.9.9:5000".parse().unwrap();
        let mut l = Limits::default();
        assert_eq!(client_ip(&l, Some(local), &h), "127.0.0.1");
        l.trust_forwarded_for = true;
        assert_eq!(client_ip(&l, Some(local), &h), "2.2.2.2");
        assert_eq!(client_ip(&l, Some(remote), &h), "9.9.9.9");
    }
}
