//! LiveKit integration: minting per-group join tokens and removing people from rooms.
//!
//! Every group is its own LiveKit room. The server only issues tokens for rooms a
//! player may be in, so the server (not the clients) enforces who hears what.

use crate::config::LiveKitConfig;
use anyhow::Result;
use fleetcomms_proto::{AppRole, Group, VoiceAccess};
use livekit_api::access_token::TokenVerifier;
use livekit_api::access_token::{AccessToken, VideoGrants};
use livekit_api::services::room::RoomClient;
use livekit_api::webhooks::WebhookReceiver;
use std::time::Duration;

/// LiveKit room name for a group.
pub fn room_name(group_id: &str) -> String {
    format!("fc_{group_id}")
}

/// What a role may do in a group.
///
/// Guests listen unless the group is opened to them. Everyone else may talk.
/// Group assignment and per-net restrictions (who may talk where) arrive with
/// build step 5; until then any non-guest may talk in any group.
pub fn access_for(role: AppRole, group: &Group, listen_only: bool) -> VoiceAccess {
    let may_talk = match role {
        AppRole::Guest => group.guests_may_talk,
        _ => true,
    };
    if may_talk && !listen_only {
        VoiceAccess::Talk
    } else {
        VoiceAccess::Listen
    }
}

#[derive(Clone)]
pub struct Voice {
    cfg: LiveKitConfig,
    rooms: std::sync::Arc<RoomClient>,
}

pub struct Participant<'a> {
    pub identity: &'a str,
    pub name: &'a str,
    pub role: AppRole,
    pub key_fingerprint: Option<&'a str>,
}

impl Voice {
    pub fn new(cfg: LiveKitConfig, api_url: &str) -> Self {
        let rooms = RoomClient::with_api_key(api_url, &cfg.api_key, &cfg.api_secret);
        Self {
            cfg,
            rooms: std::sync::Arc::new(rooms),
        }
    }

    pub fn url(&self) -> &str {
        &self.cfg.url
    }

    pub fn mint(&self, who: &Participant<'_>, room: &str, access: VoiceAccess) -> Result<String> {
        let talk = access == VoiceAccess::Talk;
        let grants = VideoGrants {
            room_join: true,
            room: room.to_string(),
            can_publish: Some(talk),
            // Microphone only: no camera or screen share in voice rooms.
            can_publish_sources: if talk {
                vec!["microphone".into()]
            } else {
                vec![]
            },
            can_subscribe: Some(true),
            // Data channel carries control messages and, later, chat.
            can_publish_data: Some(true),
            can_update_own_metadata: Some(false),
            ..Default::default()
        };
        let metadata = serde_json::json!({
            "role": who.role,
            "key_fingerprint": who.key_fingerprint,
        })
        .to_string();
        Ok(
            AccessToken::with_api_key(&self.cfg.api_key, &self.cfg.api_secret)
                .with_identity(who.identity)
                .with_name(who.name)
                .with_metadata(&metadata)
                .with_ttl(Duration::from_secs(self.cfg.token_ttl_secs))
                .with_grants(grants)
                .to_jwt()?,
        )
    }

    /// Remove a user from every room they are in. Keeps retrying (backing off to
    /// once a minute, for up to a day) until LiveKit confirms they are in no room,
    /// so an outage cannot leave a removed member connected. The LiveKit webhook
    /// separately drops them if they join again with an older grant.
    pub async fn kick_everywhere(&self, identity: &str) {
        let started = std::time::Instant::now();
        let mut delay = Duration::from_secs(1);
        loop {
            match self.try_kick_everywhere(identity).await {
                Ok(()) => return,
                Err(e) if started.elapsed() < Duration::from_secs(86_400) => {
                    tracing::warn!(error = %e, identity, retry_in = ?delay, "could not clear user from LiveKit rooms; retrying");
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(Duration::from_secs(60));
                }
                Err(e) => {
                    tracing::error!(error = %e, identity, "gave up removing user from LiveKit rooms after a day");
                    return;
                }
            }
        }
    }

    /// One pass: find every room the user is in and remove them. Succeeds only
    /// when every lookup and removal succeeded.
    async fn try_kick_everywhere(&self, identity: &str) -> Result<()> {
        for room in self.rooms.list_rooms(vec![]).await? {
            let present = self
                .rooms
                .list_participants(&room.name)
                .await?
                .iter()
                .any(|p| p.identity == identity);
            if present {
                self.try_remove_from_room(&room.name, identity).await?;
            }
        }
        Ok(())
    }

    pub async fn remove_from_room(&self, room: &str, identity: &str) {
        if let Err(e) = self.try_remove_from_room(room, identity).await {
            // Not found just means they were not in this room.
            tracing::debug!(error = %e, identity, room, "remove_participant");
        }
    }

    pub async fn try_remove_from_room(&self, room: &str, identity: &str) -> Result<()> {
        self.rooms.remove_participant(room, identity).await?;
        tracing::info!(identity, room, "removed from room");
        Ok(())
    }

    /// Verify and decode a webhook call from LiveKit.
    pub fn receive_webhook(
        &self,
        body: &str,
        auth: &str,
    ) -> Result<livekit_protocol::WebhookEvent> {
        let receiver = WebhookReceiver::new(TokenVerifier::with_api_key(
            &self.cfg.api_key,
            &self.cfg.api_secret,
        ));
        Ok(receiver.receive(body, auth.strip_prefix("Bearer ").unwrap_or(auth))?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn group(guests: bool) -> Group {
        Group {
            id: "g".into(),
            name: "Wing Alpha".into(),
            guests_may_talk: guests,
        }
    }

    #[test]
    fn guests_listen_unless_group_is_open() {
        assert_eq!(
            access_for(AppRole::Guest, &group(false), false),
            VoiceAccess::Listen
        );
        assert_eq!(
            access_for(AppRole::Guest, &group(true), false),
            VoiceAccess::Talk
        );
    }

    #[test]
    fn members_talk_and_may_choose_to_monitor() {
        assert_eq!(
            access_for(AppRole::Member, &group(false), false),
            VoiceAccess::Talk
        );
        assert_eq!(
            access_for(AppRole::Member, &group(false), true),
            VoiceAccess::Listen
        );
        assert_eq!(
            access_for(AppRole::OrgAdmin, &group(false), false),
            VoiceAccess::Talk
        );
    }

    #[test]
    fn minted_token_carries_room_and_grants() {
        let v = Voice::new(
            LiveKitConfig {
                url: "wss://lk".into(),
                api_url: None,
                api_key: "key".into(),
                api_secret: "secretsecretsecretsecretsecret12".into(),
                token_ttl_secs: 60,
            },
            "http://lk",
        );
        let who = Participant {
            identity: "discord:1",
            name: "Ace",
            role: AppRole::Guest,
            key_fingerprint: None,
        };
        let jwt = v.mint(&who, "fc_g", VoiceAccess::Listen).unwrap();
        let claims = livekit_api::access_token::Claims::from_unverified(&jwt).unwrap();
        assert_eq!(claims.sub, "discord:1");
        assert_eq!(claims.video.room, "fc_g");
        assert!(claims.video.room_join);
        assert_eq!(claims.video.can_publish, Some(false));
    }
}
