//! Who may be on which net of a channel, worked out from the database.
//!
//! The same rules mint the tokens in `POST /voice/plan` and check people who
//! join a LiveKit room (the webhook), so a grant that outlived a move, a kick
//! or a mute is cut back to what the person may do now.

use crate::db::{self, Assignment, Db, Flags};
use crate::voice::{self, RoomRef};
use anyhow::Result;
use fleetcomms_proto::{
    AppRole, Channel, Group, GroupKind, Net, Standing, VoiceAccess, net_access,
};

/// One person in one channel.
#[derive(Debug, Clone)]
pub struct Ctx {
    pub user: db::User,
    pub channel: Channel,
    pub assignment: Option<Assignment>,
    pub runs: bool,
    pub flags: Flags,
}

/// Org admins run every channel; Fleet command runs the channels they are appointed to.
pub fn runs_channel(role: AppRole, is_commander: bool) -> bool {
    role == AppRole::OrgAdmin || (role >= AppRole::FleetCommand && is_commander)
}

impl Ctx {
    pub async fn load(db: &Db, channel_id: &str, user_id: &str) -> Result<Option<Self>> {
        let (Some(user), Some(channel)) = (
            db::get_user(db, user_id).await?,
            db::get_channel(db, channel_id).await?,
        ) else {
            return Ok(None);
        };
        if user.disabled {
            return Ok(None);
        }
        let runs = runs_channel(user.role, db::is_commander(db, channel_id, user_id).await?);
        Ok(Some(Self {
            assignment: db::assignment(db, channel_id, user_id).await?,
            flags: db::flags(db, channel_id, user_id).await?,
            user,
            channel,
            runs,
        }))
    }

    pub fn standing(&self) -> Standing {
        // Discord's group lead role makes someone a lead in whatever group they
        // are in; Fleet command can also appoint anyone.
        let is_lead = self
            .assignment
            .as_ref()
            .is_some_and(|a| a.is_lead || self.user.role == AppRole::GroupLead);
        Standing {
            role: self.user.role,
            runs_channel: self.runs,
            is_lead,
            muted: self.flags.muted,
        }
    }

    pub fn group(&self, id: &str) -> Option<&Group> {
        self.channel.groups.iter().find(|g| g.id == id)
    }

    pub fn primary(&self) -> Option<&Group> {
        self.assignment
            .as_ref()
            .and_then(|a| self.group(&a.group_id))
    }

    pub fn command_net(&self) -> Option<&Group> {
        self.channel
            .groups
            .iter()
            .find(|g| g.kind == GroupKind::Command)
    }

    /// In the channel at all: assigned to a group, or running it.
    pub fn present(&self) -> bool {
        self.runs || self.primary().is_some()
    }

    /// The nets this person is on without asking to monitor anything.
    pub fn base_nets(&self) -> Vec<NetPlan> {
        let mut out = Vec::new();
        if !self.present() {
            return out;
        }
        let who = self.standing();
        let primary = self.primary();
        if let Some(g) = primary
            && let Some(access) = net_access(who, Net::Primary, Some(g))
        {
            out.push(NetPlan::group(Net::Primary, g, access));
        }
        if let Some(g) = self.command_net()
            && primary.is_none_or(|p| p.id != g.id)
            && let Some(access) = net_access(who, Net::Command, Some(g))
        {
            out.push(NetPlan::group(Net::Command, g, access));
        }
        if let Some(access) = net_access(who, Net::Broadcast, None) {
            out.push(NetPlan {
                net: Net::Broadcast,
                id: self.channel.id.clone(),
                name: format!("{} broadcast", self.channel.name),
                room: voice::broadcast_room(&self.channel.id),
                access,
            });
        }
        out
    }

    /// Listen-only access to another group, if allowed.
    pub fn monitor(&self, group_id: &str) -> Option<NetPlan> {
        if !self.present() {
            return None;
        }
        let g = self.group(group_id)?;
        let access = net_access(self.standing(), Net::Monitor, Some(g))?;
        Some(NetPlan::group(Net::Monitor, g, access))
    }

    /// The most this person may do in a LiveKit room of this channel right now.
    pub fn room_access(&self, room: &RoomRef) -> Option<VoiceAccess> {
        let id = match room {
            RoomRef::Broadcast(ch) if ch == &self.channel.id => ch,
            RoomRef::Broadcast(_) => return None,
            RoomRef::Group(g) => g,
        };
        let base = self
            .base_nets()
            .into_iter()
            .find(|n| &n.id == id)
            .map(|n| n.access);
        base.or_else(|| self.monitor(id).map(|n| n.access))
    }
}

/// One net in a plan, before a token is minted for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetPlan {
    pub net: Net,
    pub id: String,
    pub name: String,
    pub room: String,
    pub access: VoiceAccess,
}

impl NetPlan {
    fn group(net: Net, g: &Group, access: VoiceAccess) -> Self {
        Self {
            net,
            id: g.id.clone(),
            name: g.name.clone(),
            room: voice::room_name(&g.id),
            access,
        }
    }
}

/// The channel a LiveKit room belongs to.
pub async fn channel_of_room(db: &Db, room: &RoomRef) -> Result<Option<String>> {
    Ok(match room {
        RoomRef::Broadcast(ch) => Some(ch.clone()),
        RoomRef::Group(g) => db::get_group(db, g).await?.map(|(_, ch)| ch),
    })
}

/// Every LiveKit room of a channel.
pub fn rooms_of(channel: &Channel) -> Vec<String> {
    channel
        .groups
        .iter()
        .map(|g| voice::room_name(&g.id))
        .chain([voice::broadcast_room(&channel.id)])
        .collect()
}
