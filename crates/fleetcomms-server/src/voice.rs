//! LiveKit integration: minting per-group join tokens and removing people from rooms.
//!
//! Every group is its own LiveKit room. The server only issues tokens for rooms a
//! player may be in, so the server (not the clients) enforces who hears what.

use crate::config::LiveKitConfig;
use anyhow::Result;
use fleetcomms_proto::{AppRole, Group, VoiceAccess};
use livekit_api::access_token::{AccessToken, VideoGrants};
use livekit_api::services::room::RoomClient;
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

    /// Remove a user from every active room. Errors are logged, not returned:
    /// the session is already revoked, so this is best effort.
    pub async fn kick_everywhere(&self, identity: &str) {
        let rooms = match self.rooms.list_rooms(vec![]).await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(error = %e, identity, "could not list LiveKit rooms to remove user");
                return;
            }
        };
        for room in rooms {
            match self.rooms.remove_participant(&room.name, identity).await {
                Ok(()) => tracing::info!(identity, room = %room.name, "removed from room"),
                // Not found just means they were not in this room.
                Err(e) => {
                    tracing::debug!(error = %e, identity, room = %room.name, "remove_participant")
                }
            }
        }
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
