//! Types shared between the Fleetcomms org server and the desktop client.
//!
//! Everything that crosses the wire between client and org server lives here,
//! so both sides agree on JSON shapes and on what each app role may do.

pub mod chat;
pub mod mls;
pub mod update;
pub use chat::*;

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
    /// Members may use voice activation; otherwise push-to-talk only.
    #[serde(default)]
    pub voice_activation: bool,
}

/// `PATCH /channels/{id}`: change only the fields that are set (people who
/// run the channel).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UpdateChannelRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice_activation: Option<bool>,
}

/// `PUT /me/status`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct StatusRequest {
    pub away: bool,
}

/// A squad group, or the channel's command net (at most one per channel).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GroupKind {
    #[default]
    Squad,
    Command,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Group {
    pub id: String,
    pub name: String,
    /// Whether Guests may talk here (otherwise they are listen-only).
    pub guests_may_talk: bool,
    #[serde(default)]
    pub kind: GroupKind,
    /// Locked groups only take members that Fleet command assigns.
    #[serde(default)]
    pub locked: bool,
    /// Whether members of the channel may listen in from another group.
    #[serde(default = "yes")]
    pub monitor_allowed: bool,
}

pub(crate) fn yes() -> bool {
    true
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
    #[serde(default)]
    pub kind: GroupKind,
}

/// `PATCH /groups/{id}`: change only the fields that are set.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UpdateGroupRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locked: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monitor_allowed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guests_may_talk: Option<bool>,
}

// ---------------------------------------------------------------------------
// Assignments, rosters and the voice plan (build step 5)
// ---------------------------------------------------------------------------

/// One member's place in a channel.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Member {
    pub user_id: String,
    pub display_name: String,
    pub role: AppRole,
    pub group_id: String,
    pub is_lead: bool,
    /// Muted in this channel: listen only.
    #[serde(default)]
    pub muted: bool,
    /// Set themselves away.
    #[serde(default)]
    pub away: bool,
}

/// `GET /channels/{id}/roster`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Roster {
    pub channel: Channel,
    /// User ids of the Fleet command members who run this channel.
    pub commanders: Vec<String>,
    pub members: Vec<Member>,
}

/// `GET /users`: accounts that can be assigned (Fleet command and up).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UserSummary {
    pub id: String,
    pub display_name: String,
    pub role: AppRole,
    #[serde(default)]
    pub away: bool,
}

/// `POST /channels/{id}/assign`: put a member in a group (moves them if
/// they were in another group of the channel).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssignRequest {
    pub user_id: String,
    pub group_id: String,
}

/// `POST /channels/{id}/leads`, `/commanders`, `/kick`, `/mute`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserFlagRequest {
    pub user_id: String,
    /// Appoint (true) or remove (false); for `/mute`, mute or unmute.
    #[serde(default = "yes")]
    pub on: bool,
}

/// A group layout to stamp onto a channel, e.g. "Mining op".
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Template {
    pub id: String,
    pub name: String,
    pub groups: Vec<TemplateGroup>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TemplateGroup {
    pub name: String,
    #[serde(default)]
    pub kind: GroupKind,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateTemplateRequest {
    pub name: String,
    pub groups: Vec<TemplateGroup>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApplyTemplateRequest {
    pub template_id: String,
}

/// The nets a client can be on at once, each with its own PTT.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Net {
    /// Own group: PTT 1.
    Primary,
    /// The channel's command net: PTT 2 (group leads and up).
    Command,
    /// Every group in the channel: PTT 3 (Fleet command), everyone else listens.
    Broadcast,
    /// Another group, listen-only.
    Monitor,
}

impl fmt::Display for Net {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Net::Primary => "group",
            Net::Command => "command",
            Net::Broadcast => "broadcast",
            Net::Monitor => "monitor",
        })
    }
}

/// `POST /voice/plan`: the rooms to be in for one channel.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VoicePlanRequest {
    pub channel_id: String,
    /// Join this group if not assigned yet (only unlocked squad groups).
    #[serde(default)]
    pub join_group: Option<String>,
    /// Groups to listen in on.
    #[serde(default)]
    pub monitor: Vec<String>,
    /// Listen only, everywhere.
    #[serde(default)]
    pub listen_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NetGrant {
    pub net: Net,
    /// The group, or the channel id for the broadcast net.
    pub id: String,
    pub name: String,
    pub room: String,
    pub token: String,
    pub access: VoiceAccess,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VoicePlan {
    pub url: String,
    pub channel: String,
    pub grants: Vec<NetGrant>,
    /// The channel allows voice activation; otherwise push-to-talk only.
    #[serde(default)]
    pub voice_activation: bool,
}

/// Pushed by the org server over `GET /events` (WebSocket, JSON text frames).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerEvent {
    /// Your assignment or the channel's groups changed: ask for a new plan.
    PlanChanged { channel_id: String },
    /// You were removed from the channel by Fleet command.
    Kicked { channel_id: String },
    /// Fleet command muted or unmuted you in this channel.
    Muted { channel_id: String, muted: bool },
    /// A new chat message in a room you can read.
    Chat { message: ChatMessage },
    /// A message was deleted or (un)pinned: fetch the room again if it is open.
    ChatChanged { room_id: String },
    /// Rooms appeared, were archived or your access changed: list them again.
    ChatRoomsChanged,
    /// Someone set themselves away or back.
    Away { user_id: String, away: bool },
    /// A room's encryption group changed, or someone waits to be added:
    /// sync it (`/mls/...`).
    Mls { room: String },
}

/// Who someone is in a channel, for working out their nets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Standing {
    pub role: AppRole,
    /// Org admin, or Fleet command appointed to run this channel.
    pub runs_channel: bool,
    pub is_lead: bool,
    pub muted: bool,
}

/// What `who` may do on one net, or `None` if they may not be on it.
///
/// - Primary (own group): talk; Guests only where guests may talk.
/// - Command net: group leads and channel runners talk; nobody else is on it.
/// - Broadcast: channel runners talk; everyone else in the channel listens.
/// - Monitor: listen-only, when the group allows it (runners always may).
///
/// A muted member listens everywhere.
pub fn net_access(who: Standing, net: Net, group: Option<&Group>) -> Option<VoiceAccess> {
    let talk_if = |ok: bool| {
        if ok && !who.muted {
            VoiceAccess::Talk
        } else {
            VoiceAccess::Listen
        }
    };
    match net {
        Net::Primary => {
            let g = group?;
            Some(talk_if(who.role != AppRole::Guest || g.guests_may_talk))
        }
        Net::Command => (who.is_lead || who.runs_channel).then(|| talk_if(true)),
        Net::Broadcast => Some(talk_if(who.runs_channel)),
        Net::Monitor => {
            let g = group?;
            if who.runs_channel {
                return Some(VoiceAccess::Listen);
            }
            let ok = who.role != AppRole::Guest
                && g.monitor_allowed
                && (g.kind == GroupKind::Squad || who.is_lead);
            ok.then_some(VoiceAccess::Listen)
        }
    }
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

    fn group(kind: GroupKind, guests: bool, monitor: bool) -> Group {
        Group {
            id: "gr_1".into(),
            name: "Wing".into(),
            guests_may_talk: guests,
            kind,
            locked: false,
            monitor_allowed: monitor,
        }
    }

    fn who(role: AppRole, runs: bool, lead: bool) -> Standing {
        Standing {
            role,
            runs_channel: runs,
            is_lead: lead,
            muted: false,
        }
    }

    #[test]
    fn nets_follow_the_design() {
        use VoiceAccess::{Listen, Talk};
        let squad = group(GroupKind::Squad, false, true);
        let cmd = group(GroupKind::Command, false, true);
        let member = who(AppRole::Member, false, false);
        let lead = who(AppRole::GroupLead, false, true);
        let fc = who(AppRole::FleetCommand, true, false);
        let guest = who(AppRole::Guest, false, false);

        assert_eq!(net_access(member, Net::Primary, Some(&squad)), Some(Talk));
        assert_eq!(net_access(guest, Net::Primary, Some(&squad)), Some(Listen));
        assert_eq!(
            net_access(
                guest,
                Net::Primary,
                Some(&group(GroupKind::Squad, true, true))
            ),
            Some(Talk)
        );

        assert_eq!(net_access(member, Net::Command, None), None);
        assert_eq!(net_access(lead, Net::Command, None), Some(Talk));
        assert_eq!(net_access(fc, Net::Command, None), Some(Talk));

        assert_eq!(net_access(member, Net::Broadcast, None), Some(Listen));
        assert_eq!(net_access(lead, Net::Broadcast, None), Some(Listen));
        assert_eq!(net_access(fc, Net::Broadcast, None), Some(Talk));

        assert_eq!(net_access(member, Net::Monitor, Some(&squad)), Some(Listen));
        assert_eq!(net_access(member, Net::Monitor, Some(&cmd)), None);
        assert_eq!(net_access(lead, Net::Monitor, Some(&cmd)), Some(Listen));
        assert_eq!(net_access(guest, Net::Monitor, Some(&squad)), None);
        let closed = group(GroupKind::Squad, false, false);
        assert_eq!(net_access(member, Net::Monitor, Some(&closed)), None);
        assert_eq!(net_access(fc, Net::Monitor, Some(&closed)), Some(Listen));

        let muted = Standing {
            muted: true,
            ..lead
        };
        assert_eq!(net_access(muted, Net::Primary, Some(&squad)), Some(Listen));
        assert_eq!(net_access(muted, Net::Command, None), Some(Listen));
    }

    #[test]
    fn events_are_tagged() {
        let e = ServerEvent::PlanChanged {
            channel_id: "ch_1".into(),
        };
        let json = serde_json::to_string(&e).unwrap();
        assert_eq!(json, r#"{"type":"plan_changed","channel_id":"ch_1"}"#);
        assert_eq!(serde_json::from_str::<ServerEvent>(&json).unwrap(), e);
    }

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
