//! Fleet command commands: rosters, assignments, leads, locks, mutes, kicks
//! and op templates. Names are matched case-insensitively; ids work too.

use crate::api::Api;
use anyhow::{Result, bail};
use clap::Subcommand;
use fleetcomms_proto::{
    Channel, CreateTemplateRequest, Group, GroupKind, Roster, TemplateGroup, UpdateGroupRequest,
};

#[derive(Subcommand)]
pub enum TemplateCmd {
    /// List saved templates.
    List,
    /// Save a template from a channel's groups, or from names given here.
    /// e.g. `template save "Mining op" --from "Op Night"` or
    /// `template save "Mining op" --command-net "Command net" Escort Mining Hauling`
    Save {
        name: String,
        /// Copy the groups of this channel.
        #[arg(long, conflicts_with_all = ["groups", "command_net"])]
        from: Option<String>,
        /// Include a command net under this name.
        #[arg(long)]
        command_net: Option<String>,
        groups: Vec<String>,
    },
    /// Add a template's groups to a channel (groups it already has are kept).
    Apply { template: String, channel: String },
}

pub async fn find_channel(api: &mut Api, input: &str) -> Result<Channel> {
    let input = input.trim();
    let chans = api.channels().await?;
    let found = chans
        .iter()
        .find(|c| c.id == input)
        .or_else(|| chans.iter().find(|c| c.name.eq_ignore_ascii_case(input)));
    match found {
        Some(c) => Ok(c.clone()),
        None => bail!("no channel \"{input}\"; see `fleetcomms channels`"),
    }
}

pub fn find_group<'a>(ch: &'a Channel, input: &str) -> Result<&'a Group> {
    let input = input.trim();
    ch.groups
        .iter()
        .find(|g| g.id == input)
        .or_else(|| {
            ch.groups
                .iter()
                .find(|g| g.name.eq_ignore_ascii_case(input))
        })
        .ok_or_else(|| anyhow::anyhow!("no group \"{input}\" in {}", ch.name))
}

/// "Channel/Group" (or a group id) to the channel and the group.
pub async fn find_channel_group(api: &mut Api, input: &str) -> Result<(Channel, Group)> {
    if input.starts_with("gr_") {
        for c in api.channels().await? {
            if let Some(g) = c.groups.iter().find(|g| g.id == input) {
                return Ok((c.clone(), g.clone()));
            }
        }
        bail!("no group {input}");
    }
    let Some((ch, gr)) = input.split_once('/') else {
        bail!("give \"Channel/Group\" or a group id (gr_...)");
    };
    let ch = find_channel(api, ch).await?;
    let g = find_group(&ch, gr)?.clone();
    Ok((ch, g))
}

/// A user by id or display name: members of the channel first, then every account.
async fn find_user(api: &mut Api, roster: &Roster, input: &str) -> Result<(String, String)> {
    let input = input.trim();
    if let Some(m) = roster
        .members
        .iter()
        .find(|m| m.user_id == input || m.display_name.eq_ignore_ascii_case(input))
    {
        return Ok((m.user_id.clone(), m.display_name.clone()));
    }
    let users = match api.users().await {
        Ok(u) => u,
        Err(_) => bail!("nobody called \"{input}\" is in {}", roster.channel.name),
    };
    let matches: Vec<_> = users
        .iter()
        .filter(|u| u.id == input || u.display_name.eq_ignore_ascii_case(input))
        .collect();
    match matches.as_slice() {
        [u] => Ok((u.id.clone(), u.display_name.clone())),
        [] => bail!("no account \"{input}\"; see `fleetcomms users`"),
        many => {
            let ids: Vec<&str> = many.iter().map(|u| u.id.as_str()).collect();
            bail!(
                "several accounts are called \"{input}\": use the id ({})",
                ids.join(", ")
            )
        }
    }
}

fn group_flags(g: &Group) -> String {
    let mut f = Vec::new();
    if g.kind == GroupKind::Command {
        f.push("command net");
    }
    if g.locked {
        f.push("locked");
    }
    if !g.monitor_allowed {
        f.push("no monitoring");
    }
    if g.guests_may_talk {
        f.push("guests may talk");
    }
    if f.is_empty() {
        String::new()
    } else {
        format!("  [{}]", f.join(", "))
    }
}

pub fn print_channel(c: &Channel) {
    let vox = if c.voice_activation {
        "voice activation allowed"
    } else {
        "push-to-talk only"
    };
    println!("{}  ({}), {vox}", c.name, c.id);
    for g in &c.groups {
        println!("  - {}  ({}){}", g.name, g.id, group_flags(g));
    }
}

pub async fn roster(api: &mut Api, channel: &str) -> Result<()> {
    let ch = find_channel(api, channel).await?;
    let r = api.roster(&ch.id).await?;
    println!("{}", r.channel.name);
    if !r.commanders.is_empty() {
        let users = api.users().await.unwrap_or_default();
        let names: Vec<String> = r
            .commanders
            .iter()
            .map(|id| {
                users
                    .iter()
                    .find(|u| &u.id == id)
                    .map(|u| u.display_name.clone())
                    .unwrap_or_else(|| id.clone())
            })
            .collect();
        println!("  run by: {}", names.join(", "));
    }
    for g in &r.channel.groups {
        println!("  {}{}", g.name, group_flags(g));
        let members: Vec<_> = r.members.iter().filter(|m| m.group_id == g.id).collect();
        if members.is_empty() {
            println!("      (empty)");
        }
        for m in members {
            let lead = if m.is_lead { "  lead" } else { "" };
            let muted = if m.muted { "  muted" } else { "" };
            let away = if m.away { "  away" } else { "" };
            println!("      {}  ({}){lead}{muted}{away}", m.display_name, m.role);
        }
    }
    Ok(())
}

pub async fn users(api: &mut Api) -> Result<()> {
    for u in api.users().await? {
        println!("{}  ({}, {})", u.display_name, u.role, u.id);
    }
    Ok(())
}

pub async fn assign(api: &mut Api, channel: &str, user: &str, group: &str) -> Result<()> {
    let ch = find_channel(api, channel).await?;
    let g = find_group(&ch, group)?.clone();
    let r = api.roster(&ch.id).await?;
    let (id, name) = find_user(api, &r, user).await?;
    api.assign(&ch.id, &id, &g.id).await?;
    println!("{name} is now in {} ({}).", g.name, ch.name);
    Ok(())
}

pub async fn unassign(api: &mut Api, channel: &str, user: Option<&str>) -> Result<()> {
    let ch = find_channel(api, channel).await?;
    let (id, name) = match user {
        Some(u) => {
            let r = api.roster(&ch.id).await?;
            find_user(api, &r, u).await?
        }
        None => {
            let me = api
                .user()
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("no user"))?;
            (me.id, "You".to_string())
        }
    };
    api.unassign(&ch.id, &id).await?;
    println!("{name} left their group in {}.", ch.name);
    Ok(())
}

/// leads, commanders, mute or kick.
pub async fn flag(api: &mut Api, what: &str, channel: &str, user: &str, on: bool) -> Result<()> {
    let ch = find_channel(api, channel).await?;
    let r = api.roster(&ch.id).await?;
    let (id, name) = find_user(api, &r, user).await?;
    api.flag(&ch.id, what, &id, on).await?;
    let done = match (what, on) {
        ("leads", true) => "is now a group lead",
        ("leads", false) => "is no longer a group lead",
        ("commanders", true) => "now runs this channel",
        ("commanders", false) => "no longer runs this channel",
        ("mute", true) => "is muted (listen only)",
        ("mute", false) => "is unmuted",
        ("kick", true) => "was removed from the channel",
        ("kick", false) => "may join again",
        _ => "updated",
    };
    println!("{name} {done} in {}.", ch.name);
    Ok(())
}

pub struct GroupChange {
    pub lock: bool,
    pub unlock: bool,
    pub rename: Option<String>,
    pub monitor_allowed: Option<bool>,
    pub guests_may_talk: Option<bool>,
    pub dissolve: bool,
}

pub async fn group(api: &mut Api, target: &str, c: GroupChange) -> Result<()> {
    let (ch, g) = find_channel_group(api, target).await?;
    if c.dissolve {
        api.delete_group(&g.id).await?;
        println!(
            "Dissolved {} in {}; its members are unassigned.",
            g.name, ch.name
        );
        return Ok(());
    }
    let req = UpdateGroupRequest {
        name: c.rename,
        locked: if c.lock {
            Some(true)
        } else if c.unlock {
            Some(false)
        } else {
            None
        },
        monitor_allowed: c.monitor_allowed,
        guests_may_talk: c.guests_may_talk,
    };
    let g = api.update_group(&g.id, &req).await?;
    println!("{}  ({}){}", g.name, g.id, group_flags(&g));
    Ok(())
}

pub async fn add_group(
    api: &mut Api,
    channel: &str,
    name: &str,
    command_net: bool,
    guests_may_talk: bool,
) -> Result<()> {
    let ch = find_channel(api, channel).await?;
    let kind = if command_net {
        GroupKind::Command
    } else {
        GroupKind::Squad
    };
    let g = api
        .create_group(&ch.id, name, guests_may_talk, kind)
        .await?;
    println!("{}  ({}){}", g.name, g.id, group_flags(&g));
    Ok(())
}

pub async fn template(api: &mut Api, cmd: TemplateCmd) -> Result<()> {
    match cmd {
        TemplateCmd::List => {
            let ts = api.templates().await?;
            if ts.is_empty() {
                println!("No templates yet. Save one with `fleetcomms template save`.");
            }
            for t in ts {
                let groups: Vec<String> = t
                    .groups
                    .iter()
                    .map(|g| match g.kind {
                        GroupKind::Command => format!("{} (command net)", g.name),
                        GroupKind::Squad => g.name.clone(),
                    })
                    .collect();
                println!("{}: {}", t.name, groups.join(", "));
            }
        }
        TemplateCmd::Save {
            name,
            from,
            command_net,
            groups,
        } => {
            let groups: Vec<TemplateGroup> = match from {
                Some(ch) => find_channel(api, &ch)
                    .await?
                    .groups
                    .iter()
                    .map(|g| TemplateGroup {
                        name: g.name.clone(),
                        kind: g.kind,
                    })
                    .collect(),
                None => command_net
                    .map(|name| TemplateGroup {
                        name,
                        kind: GroupKind::Command,
                    })
                    .into_iter()
                    .chain(groups.into_iter().map(|name| TemplateGroup {
                        name,
                        kind: GroupKind::Squad,
                    }))
                    .collect(),
            };
            let t = api
                .save_template(&CreateTemplateRequest { name, groups })
                .await?;
            println!("Saved template {} ({} groups).", t.name, t.groups.len());
        }
        TemplateCmd::Apply { template, channel } => {
            let ch = find_channel(api, &channel).await?;
            let ts = api.templates().await?;
            let Some(t) = ts
                .iter()
                .find(|t| t.id == template || t.name.eq_ignore_ascii_case(template.trim()))
            else {
                bail!("no template \"{template}\"; see `fleetcomms template list`");
            };
            let added = api.apply_template(&ch.id, &t.id).await?;
            if added.is_empty() {
                println!("{} already has every group of {}.", ch.name, t.name);
            }
            for g in added {
                println!("  + {}  ({}){}", g.name, g.id, group_flags(&g));
            }
        }
    }
    Ok(())
}
