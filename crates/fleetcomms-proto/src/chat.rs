//! Chat groups (build step 6): who may read, post in and run each kind of
//! chat room, and the API types.
//!
//! Chat follows the voice structure. Every channel has a channel chat and a
//! command chat, every voice group a group chat (created and removed with the
//! group). On top come the org-wide announcements and org chat, ad-hoc groups
//! that members create, and direct messages.

use crate::AppRole;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatKind {
    /// Whole org, read-only except for Org admins and Fleet command.
    Announcements,
    /// Whole org (not guests).
    Org,
    /// Everyone in one voice channel.
    Channel,
    /// Fleet command and group leads of one channel.
    Command,
    /// Members of one voice group.
    Group,
    /// A group anyone can start and invite people to.
    Adhoc,
    /// Two people.
    Direct,
}

/// What someone is, as far as one chat room is concerned. The server fills in
/// the facts that apply to the room's kind and leaves the rest false.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChatStanding {
    pub role: Option<AppRole>,
    /// Assigned to a group of the room's channel, or running it.
    pub in_channel: bool,
    /// Org admin, or Fleet command appointed to run the room's channel.
    pub runs_channel: bool,
    /// A group lead anywhere in the room's channel.
    pub lead_in_channel: bool,
    /// Assigned to the room's voice group.
    pub in_group: bool,
    /// Lead of the room's voice group.
    pub leads_group: bool,
    /// Added to the ad-hoc group, or one of the two people of a direct chat.
    pub member: bool,
    /// Started the ad-hoc group.
    pub creator: bool,
}

/// What someone may do in a chat room.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatAccess {
    pub read: bool,
    pub post: bool,
    /// Pin, slow mode, mute members, retention, archive (and, for ad-hoc
    /// groups, add and remove members).
    pub admin: bool,
    /// May post pictures: the chat's admins, and members where the admins
    /// allow it.
    #[serde(default)]
    pub pictures: bool,
}

impl ChatAccess {
    const NONE: Self = Self {
        read: false,
        post: false,
        admin: false,
        pictures: false,
    };

    fn rw(ok: bool, admin: bool) -> Self {
        Self {
            read: ok || admin,
            post: ok || admin,
            admin,
            pictures: admin,
        }
    }
}

/// The rules from the design's chat table.
pub fn chat_access(kind: ChatKind, who: ChatStanding) -> ChatAccess {
    let Some(role) = who.role else {
        return ChatAccess::NONE;
    };
    let org_admin = role == AppRole::OrgAdmin;
    let guest = role == AppRole::Guest;
    match kind {
        ChatKind::Announcements => ChatAccess {
            read: !guest,
            post: role >= AppRole::FleetCommand,
            admin: org_admin,
            pictures: org_admin,
        },
        ChatKind::Org => ChatAccess::rw(!guest, org_admin),
        // Guests get the channel chat of the op they joined, and nothing else.
        ChatKind::Channel => ChatAccess::rw(who.in_channel, who.runs_channel),
        ChatKind::Command => ChatAccess::rw(who.lead_in_channel && !guest, who.runs_channel),
        ChatKind::Group => ChatAccess::rw(
            who.in_group && !guest,
            who.runs_channel || (who.leads_group && !guest),
        ),
        ChatKind::Adhoc => ChatAccess::rw(who.member && !guest, who.creator || org_admin),
        // Nobody administers direct messages.
        ChatKind::Direct => ChatAccess {
            read: who.member,
            post: who.member && !guest,
            admin: false,
            pictures: false,
        },
    }
}

/// `GET /chat/rooms`: the rooms you can read.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChatRoom {
    pub id: String,
    pub kind: ChatKind,
    /// e.g. "Op Night / Wing Alpha", "Op Night command", "Ann".
    pub name: String,
    /// The voice channel the room belongs to, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_id: Option<String>,
    pub access: ChatAccess,
    /// Seconds between two posts by the same person (admins are exempt). 0 is off.
    pub slow_mode_secs: u32,
    /// Messages older than this are deleted. `None` keeps them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retention_days: Option<u32>,
    /// Read-only, kept for reference.
    pub archived: bool,
    /// Id of the newest message, to spot unread rooms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_message_id: Option<i64>,
    /// When false only the chat's admins write in it.
    #[serde(default = "crate::yes")]
    pub members_may_post: bool,
    /// When true members may post pictures too (admins always may).
    #[serde(default)]
    pub members_may_post_pictures: bool,
    /// The largest picture this chat takes, in KB.
    #[serde(default = "default_picture_kb")]
    pub max_picture_kb: u32,
}

fn default_picture_kb() -> u32 {
    DEFAULT_PICTURE_KB
}

/// The picture size limit of a new chat, in KB.
pub const DEFAULT_PICTURE_KB: u32 = 1024;
/// The largest limit an admin can set, in KB.
pub const MAX_PICTURE_KB: u32 = 8192;

/// The picture formats chat takes (no SVG: it can carry scripts).
pub const PICTURE_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/gif", "image/webp"];

/// The picture type from its first bytes, whatever the sender claims.
pub fn sniff_picture(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

/// A picture attached to a message. Fetch it from
/// `GET /chat/pictures/{message id}`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChatPicture {
    /// One of [`PICTURE_TYPES`].
    pub mime: String,
    pub bytes: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChatMessage {
    pub id: i64,
    pub room_id: String,
    pub author_id: String,
    pub author_name: String,
    pub body: String,
    /// Unix seconds.
    pub at: i64,
    pub pinned: bool,
    /// Set when the message is a picture; `body` is then its caption (may be empty).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picture: Option<ChatPicture>,
    /// Set when `body` (and the picture) are sealed with this group key;
    /// `body` is then base64.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sealed: Option<crate::mls::Sealed>,
}

/// The longest message, in characters.
pub const MAX_CHAT_MESSAGE: usize = 2000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PostMessageRequest {
    pub body: String,
    /// The key `body` is sealed with (base64 then).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sealed: Option<crate::mls::Sealed>,
}

/// The longest sealed message body (base64 of up to 4 bytes a character,
/// plus nonce and tag).
pub const MAX_SEALED_MESSAGE: usize = (MAX_CHAT_MESSAGE * 4 + 28).div_ceil(3) * 4;

/// `PATCH /chat/rooms/{id}`: change only the fields that are set.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UpdateChatRoomRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slow_mode_secs: Option<u32>,
    /// 0 keeps messages forever.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retention_days: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived: Option<bool>,
    /// Ad-hoc groups only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// false: only the chat's admins write.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub members_may_post: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub members_may_post_pictures: Option<bool>,
    /// 1 to [`MAX_PICTURE_KB`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_picture_kb: Option<u32>,
}

/// `POST /chat/rooms/{id}/clear`: delete a chat's messages (admins).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ClearChatRequest {
    /// Only the pictures; text messages stay.
    #[serde(default)]
    pub pictures_only: bool,
}

/// `POST /chat/rooms/{id}/mute`: stop someone posting for a while.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMuteRequest {
    pub user_id: String,
    /// 0 lifts the mute.
    pub minutes: u32,
}

/// `POST /chat/adhoc`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateAdhocRequest {
    pub name: String,
    /// User ids to add besides yourself.
    #[serde(default)]
    pub members: Vec<String>,
}

/// `POST /chat/rooms/{id}/members`: add (on) or remove someone (ad-hoc groups).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMemberRequest {
    pub user_id: String,
    #[serde(default = "crate::yes")]
    pub on: bool,
}

/// `POST /chat/direct`: open (or find) the direct chat with someone.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DirectRequest {
    pub user_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PinRequest {
    #[serde(default = "crate::yes")]
    pub on: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn who(role: AppRole) -> ChatStanding {
        ChatStanding {
            role: Some(role),
            ..Default::default()
        }
    }

    #[test]
    fn chat_follows_the_design_table() {
        let member = who(AppRole::Member);
        let guest = who(AppRole::Guest);
        let fc = who(AppRole::FleetCommand);
        let admin = who(AppRole::OrgAdmin);

        // Announcements: everyone but guests reads; Fleet command and up post.
        let a = |w| chat_access(ChatKind::Announcements, w);
        assert!(a(member).read && !a(member).post);
        assert!(!a(guest).read);
        assert!(a(fc).post && !a(fc).admin);
        assert!(a(admin).admin);

        // Org chat: not guests.
        assert!(chat_access(ChatKind::Org, member).post);
        assert!(!chat_access(ChatKind::Org, guest).read);

        // Channel chat: whoever is in the channel, guests included.
        let in_ch = ChatStanding {
            in_channel: true,
            ..guest
        };
        assert!(chat_access(ChatKind::Channel, in_ch).post);
        assert!(!chat_access(ChatKind::Channel, member).read);

        // Command chat: leads and runners.
        let lead = ChatStanding {
            in_channel: true,
            lead_in_channel: true,
            ..member
        };
        assert!(chat_access(ChatKind::Command, lead).post);
        assert!(!chat_access(ChatKind::Command, in_ch).read);
        let runner = ChatStanding {
            runs_channel: true,
            ..fc
        };
        assert!(chat_access(ChatKind::Command, runner).admin);

        // Group chat: its members; the lead and runners administer.
        let in_group = ChatStanding {
            in_group: true,
            ..member
        };
        assert!(chat_access(ChatKind::Group, in_group).post);
        assert!(!chat_access(ChatKind::Group, in_group).admin);
        let group_lead = ChatStanding {
            leads_group: true,
            ..in_group
        };
        assert!(chat_access(ChatKind::Group, group_lead).admin);
        assert!(chat_access(ChatKind::Group, runner).read);

        // Ad-hoc: members; creator and Org admins administer.
        let m = ChatStanding {
            member: true,
            ..member
        };
        assert!(chat_access(ChatKind::Adhoc, m).post && !chat_access(ChatKind::Adhoc, m).admin);
        assert!(chat_access(ChatKind::Adhoc, admin).admin);
        assert!(!chat_access(ChatKind::Adhoc, member).read);

        // Direct: the two people only; nobody administers.
        assert!(chat_access(ChatKind::Direct, m).post);
        assert!(!chat_access(ChatKind::Direct, admin).read);
        assert!(
            !chat_access(
                ChatKind::Direct,
                ChatStanding {
                    member: true,
                    ..admin
                }
            )
            .admin
        );

        // No account, no access.
        assert_eq!(
            chat_access(ChatKind::Org, ChatStanding::default()),
            ChatAccess::default()
        );
    }
}
