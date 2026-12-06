//! `fleetcomms chat`: read and write the org's chat groups from the terminal.
//! Rooms and people are matched by name (case-insensitive) or id.

use crate::api::Api;
use crate::events::{self, Update};
use anyhow::{Result, bail};
use clap::Subcommand;
use fleetcomms_proto::{ChatKind, ChatMessage, ChatRoom, ServerEvent, UpdateChatRoomRequest};
use std::collections::HashMap;
use tokio::sync::mpsc;

#[derive(Subcommand)]
pub enum ChatCmd {
    /// List the chats you can read.
    Rooms {
        /// Also show archived chats.
        #[arg(long)]
        archived: bool,
    },
    /// Show a chat's latest messages, e.g. `chat read "Op Night / Wing Alpha"`.
    Read {
        room: String,
        #[arg(long, default_value_t = 30)]
        limit: u32,
        /// Only pinned messages.
        #[arg(long)]
        pinned: bool,
    },
    /// Post a message: `chat send "Org chat" Who is up for mining?`
    Send {
        room: String,
        #[arg(required = true, trailing_var_arg = true)]
        text: Vec<String>,
    },
    /// Follow every chat you can read as messages arrive. Ctrl+C stops.
    Tail,
    /// Send a direct message: `chat dm Ann Meet at Port Olisar`
    Dm {
        user: String,
        #[arg(required = true, trailing_var_arg = true)]
        text: Vec<String>,
    },
    /// Start an ad-hoc chat group: `chat new "Wingmen" Ann Ben`
    New { name: String, members: Vec<String> },
    /// Add someone to an ad-hoc group.
    Add { room: String, user: String },
    /// Remove someone from an ad-hoc group (its creator and Org admins).
    Remove { room: String, user: String },
    /// Leave an ad-hoc group.
    Leave { room: String },
    /// Pin (or with --undo unpin) a message by its number.
    Pin {
        id: i64,
        #[arg(long)]
        undo: bool,
    },
    /// Delete a message by its number (your own, or as the chat's admin).
    Delete { id: i64 },
    /// Slow mode: seconds between two posts per person (0 turns it off).
    Slow { room: String, seconds: u32 },
    /// Delete messages older than this many days (0 keeps them).
    Retention { room: String, days: u32 },
    /// Archive a chat (read-only), or with --undo reopen it.
    Archive {
        room: String,
        #[arg(long)]
        undo: bool,
    },
    /// Stop someone posting in a chat for a number of minutes (0 lifts it).
    Mute {
        room: String,
        user: String,
        minutes: u32,
    },
}

/// A short tag for a room in one-line output.
pub fn tag(room: &ChatRoom) -> String {
    match room.kind {
        ChatKind::Direct => format!("DM {}", room.name),
        _ => room.name.clone(),
    }
}

pub fn line(room: &str, m: &ChatMessage) -> String {
    let pin = if m.pinned { " [pinned]" } else { "" };
    format!("[{room}] {}: {}  (#{}){pin}", m.author_name, m.body, m.id)
}

async fn find_room(api: &mut Api, input: &str) -> Result<ChatRoom> {
    let input = input.trim();
    let rooms = api.chat_rooms().await?;
    let found = rooms
        .iter()
        .find(|r| r.id == input)
        .or_else(|| rooms.iter().find(|r| r.name.eq_ignore_ascii_case(input)))
        .or_else(|| {
            // "Op Night/Wing Alpha" as typed for voice also finds "Op Night / Wing Alpha".
            let squashed = input.replace(' ', "").to_lowercase();
            rooms
                .iter()
                .find(|r| r.name.replace(' ', "").to_lowercase() == squashed)
        });
    match found {
        Some(r) => Ok(r.clone()),
        None => {
            let names: Vec<&str> = rooms.iter().map(|r| r.name.as_str()).collect();
            bail!("no chat \"{input}\"; yours are: {}", names.join(", "))
        }
    }
}

async fn find_user(api: &mut Api, input: &str) -> Result<(String, String)> {
    let input = input.trim();
    let users = api.users().await?;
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

pub async fn run(api: &mut Api, cmd: ChatCmd) -> Result<()> {
    match cmd {
        ChatCmd::Rooms { archived } => {
            for r in api.chat_rooms().await? {
                if r.archived && !archived {
                    continue;
                }
                let mut notes = Vec::new();
                if !r.access.post {
                    notes.push("read-only".to_string());
                }
                if r.access.admin {
                    notes.push("you administer it".to_string());
                }
                if r.slow_mode_secs > 0 {
                    notes.push(format!("slow mode {}s", r.slow_mode_secs));
                }
                if let Some(d) = r.retention_days {
                    notes.push(format!("kept {d} days"));
                }
                if r.archived {
                    notes.push("archived".to_string());
                }
                let notes = if notes.is_empty() {
                    String::new()
                } else {
                    format!("  [{}]", notes.join(", "))
                };
                println!("{}{notes}", tag(&r));
            }
        }
        ChatCmd::Read {
            room,
            limit,
            pinned,
        } => {
            let r = find_room(api, &room).await?;
            let msgs = api.chat_history(&r.id, limit, pinned).await?;
            if msgs.is_empty() {
                println!("No messages yet.");
            }
            for m in msgs {
                println!("{}", line(&tag(&r), &m));
            }
        }
        ChatCmd::Send { room, text } => {
            let r = find_room(api, &room).await?;
            let m = api.chat_post(&r.id, &text.join(" ")).await?;
            println!("{}", line(&tag(&r), &m));
        }
        ChatCmd::Dm { user, text } => {
            let (id, _) = find_user(api, &user).await?;
            let room = api.chat_direct(&id).await?;
            let m = api.chat_post(&room, &text.join(" ")).await?;
            println!("{}", line(&format!("DM {user}"), &m));
        }
        ChatCmd::Tail => tail(api).await?,
        ChatCmd::New { name, members } => {
            let mut ids = Vec::new();
            for m in &members {
                ids.push(find_user(api, m).await?.0);
            }
            api.chat_adhoc(&name, ids).await?;
            println!("Started {name} with {} others.", members.len());
        }
        ChatCmd::Add { room, user } => {
            let r = find_room(api, &room).await?;
            let (id, name) = find_user(api, &user).await?;
            api.chat_member(&r.id, &id, true).await?;
            println!("Added {name} to {}.", r.name);
        }
        ChatCmd::Remove { room, user } => {
            let r = find_room(api, &room).await?;
            let (id, name) = find_user(api, &user).await?;
            api.chat_member(&r.id, &id, false).await?;
            println!("Removed {name} from {}.", r.name);
        }
        ChatCmd::Leave { room } => {
            let r = find_room(api, &room).await?;
            let me = api.user().map(|u| u.id.clone()).unwrap_or_default();
            api.chat_member(&r.id, &me, false).await?;
            println!("Left {}.", r.name);
        }
        ChatCmd::Pin { id, undo } => {
            api.chat_pin(id, !undo).await?;
            println!(
                "Message #{id} {}.",
                if undo { "unpinned" } else { "pinned" }
            );
        }
        ChatCmd::Delete { id } => {
            api.chat_delete(id).await?;
            println!("Message #{id} deleted.");
        }
        ChatCmd::Slow { room, seconds } => {
            let r = find_room(api, &room).await?;
            let req = UpdateChatRoomRequest {
                slow_mode_secs: Some(seconds),
                ..Default::default()
            };
            api.chat_update(&r.id, &req).await?;
            println!(
                "Slow mode in {}: {}",
                r.name,
                if seconds == 0 {
                    "off".into()
                } else {
                    format!("{seconds}s")
                }
            );
        }
        ChatCmd::Retention { room, days } => {
            let r = find_room(api, &room).await?;
            let req = UpdateChatRoomRequest {
                retention_days: Some(days),
                ..Default::default()
            };
            api.chat_update(&r.id, &req).await?;
            if days == 0 {
                println!("{} keeps its messages.", r.name);
            } else {
                println!("{} deletes messages after {days} days.", r.name);
            }
        }
        ChatCmd::Archive { room, undo } => {
            let r = find_room(api, &room).await?;
            let req = UpdateChatRoomRequest {
                archived: Some(!undo),
                ..Default::default()
            };
            api.chat_update(&r.id, &req).await?;
            println!("{} {}.", r.name, if undo { "reopened" } else { "archived" });
        }
        ChatCmd::Mute {
            room,
            user,
            minutes,
        } => {
            let r = find_room(api, &room).await?;
            let (id, name) = find_user(api, &user).await?;
            api.chat_mute(&r.id, &id, minutes).await?;
            if minutes == 0 {
                println!("{name} may post in {} again.", r.name);
            } else {
                println!("{name} cannot post in {} for {minutes} minutes.", r.name);
            }
        }
    }
    Ok(())
}

/// Room names by id, refreshed when rooms change.
pub struct Names(HashMap<String, ChatRoom>);

impl Names {
    pub async fn load(api: &mut Api) -> Result<Self> {
        Ok(Self(
            api.chat_rooms()
                .await?
                .into_iter()
                .map(|r| (r.id.clone(), r))
                .collect(),
        ))
    }

    pub fn get(&self, id: &str) -> Option<&ChatRoom> {
        self.0.get(id)
    }
}

async fn tail(api: &mut Api) -> Result<()> {
    let mut names = Names::load(api).await?;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (url, token) = api.events_endpoint().await?;
    let mut task = events::spawn(&url, &token, tx.clone()).await?;
    println!("Following your chats. Ctrl+C stops.");
    loop {
        tokio::select! {
            up = rx.recv() => match up {
                Some(Update::Event(ServerEvent::Chat { message })) => {
                    if names.get(&message.room_id).is_none() {
                        names = Names::load(api).await?;
                    }
                    let room = names.get(&message.room_id).map(tag).unwrap_or_else(|| message.room_id.clone());
                    println!("{}", line(&room, &message));
                }
                Some(Update::Event(ServerEvent::ChatRoomsChanged)) => names = Names::load(api).await?,
                Some(Update::Event(_)) => {}
                Some(Update::Closed) | None => {
                    println!("(connection lost, reconnecting...)");
                    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                    let (url, token) = api.events_endpoint().await?;
                    task = events::spawn(&url, &token, tx.clone()).await?;
                }
            },
            _ = tokio::signal::ctrl_c() => break,
        }
    }
    task.abort();
    Ok(())
}
