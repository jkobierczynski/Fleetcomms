//! Types shared between the Fleetcomms org server and the desktop client.
//!
//! Everything that crosses the wire between client and org server lives here,
//! so both sides agree on JSON shapes and on what each app role may do.

use base64::Engine;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fmt;
use std::str::FromStr;

/// The five app roles from the design. Discord roles map onto these;
/// the ordering is meaningful: a higher variant outranks a lower one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppRole {
    Guest,
    Member,
    GroupLead,
    FleetCommand,
    OrgAdmin,
}

impl AppRole {
    pub const ALL: [AppRole; 5] = [
        AppRole::Guest,
        AppRole::Member,
        AppRole::GroupLead,
        AppRole::FleetCommand,
        AppRole::OrgAdmin,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            AppRole::Guest => "guest",
            AppRole::Member => "member",
            AppRole::GroupLead => "group_lead",
            AppRole::FleetCommand => "fleet_command",
            AppRole::OrgAdmin => "org_admin",
        }
    }

    /// Whether this role may issue invite codes (Org admin and Fleet command).
    pub fn can_issue_invites(self) -> bool {
        self >= AppRole::FleetCommand
    }

    /// Whether this role may create and remove channels.
    pub fn can_manage_channels(self) -> bool {
        self == AppRole::OrgAdmin
    }

    /// Whether this role may create, rename and dissolve groups.
    pub fn can_manage_groups(self) -> bool {
        self >= AppRole::FleetCommand
    }

    /// The highest role an invite issued by this role may grant.
    /// Fleet command may invite up to Member; Org admins may grant anything.
    pub fn max_invite_role(self) -> Option<AppRole> {
        match self {
            AppRole::OrgAdmin => Some(AppRole::OrgAdmin),
            AppRole::FleetCommand => Some(AppRole::Member),
            _ => None,
        }
    }
}

impl fmt::Display for AppRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AppRole {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        AppRole::ALL
            .into_iter()
            .find(|r| r.as_str() == s)
            .ok_or_else(|| format!("unknown app role `{s}`"))
    }
}

/// What a member may do in one group's LiveKit room.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoiceAccess {
    /// May talk and listen.
    Talk,
    /// May only listen (monitoring, or Guests in closed groups).
    Listen,
}

/// Short, human-comparable fingerprint of a device public key.
/// Shown next to each member so a compromised server cannot slip in an impostor.
/// Format: 8 groups of 4 hex characters from SHA-256 of the raw key.
pub fn key_fingerprint(public_key: &[u8]) -> String {
    let digest = Sha256::digest(public_key);
    digest[..16]
        .chunks(2)
        .map(|c| format!("{:02x}{:02x}", c[0], c[1]))
        .collect::<Vec<_>>()
        .join("-")
}

/// The bytes a client signs with its device key when exchanging a login code
/// or redeeming an invite. Domain-separated so the signature cannot be replayed elsewhere.
pub fn proof_message(code: &str) -> Vec<u8> {
    format!("fleetcomms-device-proof-v1:{}", code.trim()).into_bytes()
}

/// Encode bytes as URL-safe base64 without padding (used for keys on the wire).
pub fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// Decode URL-safe base64 without padding.
pub fn unb64(s: &str) -> Result<Vec<u8>, base64::DecodeError> {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(s)
}

// ---------------------------------------------------------------------------
// Auth API
// ---------------------------------------------------------------------------

/// `POST /auth/exchange`: trade the one-time code from the loopback redirect
/// for an org session, binding the device key on first login.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExchangeRequest {
    pub code: String,
    /// Ed25519 public key, base64url.
    pub device_public_key: String,
    /// Ed25519 signature over [`proof_message`]`(code)`, base64url: proves the
    /// client holds the private half of `device_public_key`.
    pub signature: String,
}

/// `POST /auth/invite`: redeem an invite code for a local (non-Discord) account.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RedeemInviteRequest {
    pub code: String,
    pub display_name: String,
    /// Ed25519 public key, base64url.
    pub device_public_key: String,
    /// Ed25519 signature over [`proof_message`]`(code)`, base64url.
    pub signature: String,
}

/// `POST /auth/refresh`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RefreshRequest {
    pub refresh_token: String,
}

/// Returned by exchange, invite redemption and refresh.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionResponse {
    /// Short-lived bearer token for the org API.
    pub access_token: String,
    /// Seconds until `access_token` expires.
    pub expires_in: u64,
    /// Long-lived, single-use refresh token; a new one comes with every refresh.
    pub refresh_token: String,
    pub user: UserInfo,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UserInfo {
    /// Stable org user id: `discord:<snowflake>` or `local:<uuid>`.
    pub id: String,
    pub display_name: String,
    pub role: AppRole,
    /// Fingerprint of the device key bound to this account, if any.
    pub key_fingerprint: Option<String>,
}

// ---------------------------------------------------------------------------
// Channels, groups and voice tokens
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Channel {
    pub id: String,
    pub name: String,
    pub groups: Vec<Group>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Group {
    pub id: String,
    pub name: String,
    /// Whether Guests may talk here (otherwise they are listen-only).
    pub guests_may_talk: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateChannelRequest {
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateGroupRequest {
    pub name: String,
    #[serde(default)]
    pub guests_may_talk: bool,
}

/// `POST /voice/token`: ask for a LiveKit token for one group.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VoiceTokenRequest {
    pub group_id: String,
    /// Ask for listen-only even if talking would be allowed (monitoring).
    #[serde(default)]
    pub listen_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VoiceTokenResponse {
    /// WebSocket URL of the LiveKit server.
    pub url: String,
    /// LiveKit access token (JWT) scoped to one room.
    pub token: String,
    pub room: String,
    pub access: VoiceAccess,
}

// ---------------------------------------------------------------------------
// Invites
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateInviteRequest {
    pub role: AppRole,
    /// Lifetime of the code in hours (default 48).
    #[serde(default)]
    pub expires_in_hours: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InviteResponse {
    pub code: String,
    pub role: AppRole,
    /// Unix seconds.
    pub expires_at: i64,
}

/// Error body returned by the org server.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiError {
    pub error: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles_are_ordered_by_rank() {
        assert!(AppRole::OrgAdmin > AppRole::FleetCommand);
        assert!(AppRole::FleetCommand > AppRole::GroupLead);
        assert!(AppRole::GroupLead > AppRole::Member);
        assert!(AppRole::Member > AppRole::Guest);
    }

    #[test]
    fn role_round_trips_through_strings_and_json() {
        for r in AppRole::ALL {
            assert_eq!(r.as_str().parse::<AppRole>().unwrap(), r);
            let json = serde_json::to_string(&r).unwrap();
            assert_eq!(json, format!("\"{}\"", r.as_str()));
        }
    }

    #[test]
    fn invite_limits() {
        assert_eq!(AppRole::Member.max_invite_role(), None);
        assert_eq!(
            AppRole::FleetCommand.max_invite_role(),
            Some(AppRole::Member)
        );
        assert!(AppRole::FleetCommand.can_issue_invites());
        assert!(!AppRole::GroupLead.can_issue_invites());
    }

    #[test]
    fn fingerprint_is_stable_and_formatted() {
        let fp = key_fingerprint(&[1u8; 32]);
        assert_eq!(fp.len(), 8 * 4 + 7);
        assert_eq!(fp, key_fingerprint(&[1u8; 32]));
        assert_ne!(fp, key_fingerprint(&[2u8; 32]));
    }
}
