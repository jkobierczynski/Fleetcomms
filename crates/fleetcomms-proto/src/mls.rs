//! End-to-end encryption: the org server is the delivery service for MLS
//! groups, one group per chat room and one per voice room.
//!
//! The server stores key packages, commits and welcomes, and decides who
//! *should* be in a group (whoever may read the chat or be in the voice
//! room). It never sees a key: members' devices add and remove each other,
//! and every commit gives the group a new key.
//!
//! A room's group is named `<room>#<generation>`. A new generation starts the
//! room over when its group is lost (nobody who holds it is around).
//!
//! Binary values (key packages, commits, welcomes, sealed chat) travel as
//! URL-safe base64 without padding ([`crate::b64`]).

use serde::{Deserialize, Serialize};

/// Keep at least this many unused key packages on the server.
pub const KEY_PACKAGE_TARGET: u32 = 10;

/// The group name for a room's generation.
pub fn group_name(room: &str, generation: u64) -> String {
    format!("{room}#{generation}")
}

/// The room and generation of a group name.
pub fn parse_group(group: &str) -> Option<(&str, u64)> {
    let (room, generation) = group.rsplit_once('#')?;
    Some((room, generation.parse().ok()?))
}

/// A device's MLS identity: the user and the fingerprint of the device key
/// they signed in with.
pub fn device_identity(user_id: &str, key_fingerprint: &str) -> String {
    format!("{user_id}/{key_fingerprint}")
}

/// The user of a device identity.
pub fn identity_user(identity: &str) -> &str {
    identity.rsplit_once('/').map_or(identity, |(u, _)| u)
}

/// `POST /mls/key-packages`
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct KeyPackageUpload {
    pub key_packages: Vec<String>,
}

/// `GET /mls/key-packages`, and the answer to an upload.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct KeyPackageCount {
    /// Unused key packages of this device on the server.
    pub available: u32,
}

/// `POST /mls/status`: rooms to report on.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MlsStatusRequest {
    pub rooms: Vec<String>,
}

/// One room's group as the server sees it, for the asking device.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MlsRoomState {
    pub room: String,
    /// The current group, if the room has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    pub epoch: u64,
    /// This device is in the group (as far as accepted commits go).
    pub member: bool,
    /// This device may start a new generation: nobody else in the group is
    /// connected to answer a request.
    pub may_reset: bool,
    /// The name a new generation must have.
    pub next_group: String,
}

/// `POST /mls/rooms/{room}/create`
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MlsCreateRequest {
    pub group: String,
    /// The new group's GroupInfo with its ratchet tree, signed by the
    /// creating device: the server follows the group's public state from it
    /// and verifies every commit against that.
    #[serde(default)]
    pub group_info: String,
}

/// `GET /mls/rooms/{room}/pending`: what a member should commit.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MlsPending {
    pub group: String,
    pub epoch: u64,
    #[serde(default)]
    pub adds: Vec<MlsAdd>,
    /// Device identities to remove.
    #[serde(default)]
    pub removes: Vec<String>,
}

impl MlsPending {
    pub fn is_empty(&self) -> bool {
        self.adds.is_empty() && self.removes.is_empty()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MlsAdd {
    pub identity: String,
    pub key_package_id: i64,
    pub key_package: String,
}

/// `POST /mls/rooms/{room}/commit`. The server takes it only if `epoch` is
/// still the group's epoch (409 otherwise: fetch the commits and try again).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MlsCommitRequest {
    pub group: String,
    pub epoch: u64,
    pub commit: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub welcome: Option<String>,
    /// Key packages (by id, from the pending list) the commit adds.
    #[serde(default)]
    pub adds: Vec<i64>,
    /// Device identities the commit removes.
    #[serde(default)]
    pub removes: Vec<String>,
}

/// `GET /mls/rooms/{room}/commits?group=..&since=..`: commits from epoch
/// `since` on, in order. Each moves the group from `epoch` to `epoch + 1`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MlsCommitEntry {
    pub epoch: u64,
    pub commit: String,
}

/// `GET /mls/welcomes`: groups this device was added to.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MlsWelcome {
    pub id: i64,
    pub room: String,
    pub group: String,
    /// The epoch the welcome starts at.
    pub epoch: u64,
    pub welcome: String,
}

/// Which key sealed a chat message or picture.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct Sealed {
    pub group: String,
    pub epoch: u64,
}

/// What a sealed message or picture is bound to (AES-GCM associated data),
/// so it cannot be replayed in another room or under another key.
pub fn sealed_aad(room: &str, sealed: &Sealed, what: &str) -> Vec<u8> {
    format!(
        "fleetcomms {what} v1\n{room}\n{}\n{}",
        sealed.group, sealed.epoch
    )
    .into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_round_trip() {
        let g = group_name("c_ab#c", 3);
        assert_eq!(parse_group(&g), Some(("c_ab#c", 3)));
        assert_eq!(parse_group("org"), None);
        let id = device_identity("discord:1", "ab:cd");
        assert_eq!(identity_user(&id), "discord:1");
    }
}
