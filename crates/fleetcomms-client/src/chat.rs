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
    /// The in-game typing hotkey: `chat hotkey shift+enter`, `chat hotkey f9`,
    /// `chat hotkey --press` (press a key or joystick button), `chat hotkey off`.
    /// Without arguments, shows it.
    Hotkey {
        key: Option<String>,
        /// Press the key or button to use instead of typing its name.
        #[arg(long, conflicts_with = "key")]
        press: bool,
    },
    /// Buttons that post a fixed message while in voice, e.g. RTB.
    Canned {
        #[command(subcommand)]
        cmd: Option<CannedCmd>,
    },
    /// Post a picture (PNG, JPEG, GIF or WebP): `chat picture "Org chat" route.png Tonight's route`
    Picture {
        room: String,
        file: std::path::PathBuf,
        #[arg(trailing_var_arg = true)]
        caption: Vec<String>,
    },
    /// Save a picture from a message: `chat save-picture 42 route.png`
    SavePicture { id: i64, file: std::path::PathBuf },
    /// Delete all of a chat's messages, or with --pictures only its pictures (admins).
    Clear {
        room: String,
        #[arg(long)]
        pictures: bool,
    },
    /// A chat's rules (admins): `chat rules "Org chat" --members-write off --member-pictures on --picture-kb 2048`
    Rules {
        room: String,
        /// Whether members may write; off leaves the chat to its admins.
        #[arg(long)]
        members_write: Option<OnOff>,
        /// Whether members may post pictures (admins always may).
        #[arg(long)]
        member_pictures: Option<OnOff>,
        /// The largest picture, in KB.
        #[arg(long)]
        picture_kb: Option<u32>,
    },
    /// How long chat lines stay in the overlay: `chat overlay-seconds 20`
    OverlaySeconds { seconds: u32 },
    /// Read incoming chat aloud while in voice: `chat speak on --rate 2`.
    Speak {
        /// on or off; without it, shows the setting.
        state: Option<OnOff>,
        /// -10 (slow) to 10 (fast).
        #[arg(long, allow_hyphen_values = true)]
        rate: Option<i32>,
        /// 0 to 100.
        #[arg(long)]
        volume: Option<u16>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum OnOff {
    On,
    Off,
}

#[derive(Subcommand)]
pub enum CannedCmd {
    /// Show the canned messages and their buttons.
    List,
    /// Add one: `chat canned add RTB --to group`, then press the button.
    Add {
        #[arg(required = true, trailing_var_arg = true)]
        text: Vec<String>,
        #[arg(long, value_enum, default_value = "group")]
        to: crate::config::CannedTo,
    },
    /// Remove one by its number in the list.
    Remove { number: usize },
}

/// Handle the settings commands, which only change client.toml; anything
/// else is handed back to run against the server.
pub async fn settings(cmd: ChatCmd) -> Result<Option<ChatCmd>> {
    use crate::config::Config;
    match cmd {
        ChatCmd::Hotkey { key, press } => {
            let mut cfg = Config::load()?;
            let new = if press {
                println!(
                    "Press the key or joystick button that opens the chat box in game. Esc cancels."
                );
                match capture().await? {
                    Some(b) => Some(b.to_string()),
                    None => {
                        println!("Cancelled. Nothing changed.");
                        return Ok(None);
                    }
                }
            } else {
                key
            };
            match new {
                None => {}
                Some(k) if k.trim().eq_ignore_ascii_case("off") => cfg.chat.hotkey = "off".into(),
                Some(k) => {
                    let h: crate::hotkey::Hotkey = k.parse()?;
                    for line in cfg.release(h.key, None)? {
                        println!("{line}");
                    }
                    cfg.chat.hotkey = h.to_string();
                }
            }
            match cfg.chat.hotkey()? {
                Some(h) => println!(
                    "{} opens the chat box while you are in voice (with the overlay on).",
                    h.describe()
                ),
                None => {
                    println!("No chat hotkey. Set one with `fleetcomms chat hotkey shift+enter`.")
                }
            }
            cfg.save()?;
        }
        ChatCmd::Canned { cmd } => {
            let mut cfg = Config::load()?;
            match cmd.unwrap_or(CannedCmd::List) {
                CannedCmd::List => {}
                CannedCmd::Add { text, to } => {
                    let text = text.join(" ").trim().to_string();
                    if text.is_empty() || text.chars().count() > fleetcomms_proto::MAX_CHAT_MESSAGE
                    {
                        bail!(
                            "the message must be 1 to {} characters",
                            fleetcomms_proto::MAX_CHAT_MESSAGE
                        );
                    }
                    println!(
                        "Press the key, mouse button (middle, 4 or 5) or joystick button that sends \"{text}\". Esc cancels."
                    );
                    let Some(b) = capture().await? else {
                        println!("Cancelled. Nothing changed.");
                        return Ok(None);
                    };
                    for line in cfg.release(b, None)? {
                        println!("{line}");
                    }
                    if cfg.chat.hotkey().ok().flatten().is_some_and(|h| h.key == b) {
                        bail!("{} opens the chat box; pick another button", b.describe());
                    }
                    cfg.chat.canned.push(crate::config::Canned {
                        binding: b.to_string(),
                        text,
                        to,
                    });
                }
                CannedCmd::Remove { number } => {
                    if number == 0 || number > cfg.chat.canned.len() {
                        bail!("there is no canned message {number}; see `fleetcomms chat canned`");
                    }
                    let c = cfg.chat.canned.remove(number - 1);
                    println!("Removed \"{}\".", c.text);
                }
            }
            cfg.save()?;
            let all = cfg.chat.canned()?;
            if all.is_empty() {
                println!("No canned messages. Add one with `fleetcomms chat canned add RTB`.");
            }
            for (i, (b, c)) in all.iter().enumerate() {
                println!(
                    "{:>2}. {}  ->  \"{}\" to the {} chat",
                    i + 1,
                    b.describe(),
                    c.text,
                    c.to.tag()
                );
            }
        }
        ChatCmd::OverlaySeconds { seconds } => {
            let range = crate::config::OVERLAY_SECS;
            if !range.contains(&seconds) {
                bail!("pick {} to {} seconds", range.start(), range.end());
            }
            let mut cfg = Config::load()?;
            cfg.chat.overlay_secs = seconds;
            cfg.save()?;
            println!("Chat lines stay in the overlay for {seconds} seconds.");
        }
        ChatCmd::Speak {
            state,
            rate,
            volume,
        } => {
            let mut cfg = Config::load()?;
            if let Some(s) = state {
                cfg.chat.speak = s == OnOff::On;
            }
            if let Some(r) = rate {
                if !(-10..=10).contains(&r) {
                    bail!("rate must be between -10 and 10");
                }
                cfg.chat.speak_rate = r;
            }
            if let Some(v) = volume {
                if v > 100 {
                    bail!("volume must be between 0 and 100");
                }
                cfg.chat.speak_volume = v;
            }
            cfg.save()?;
            let c = &cfg.chat;
            println!(
                "Reading chat aloud: {} (rate {}, volume {}).",
                if c.speak { "on" } else { "off" },
                c.speak_rate,
                c.speak_volume
            );
            if c.speak && (state.is_some() || rate.is_some() || volume.is_some()) {
                // A sample, so the rate and volume can be judged.
                if let Ok(sp) = fleetcomms_overlay::Speaker::start(c.speak_rate, c.speak_volume) {
                    sp.say("Lead, group: form up on me, heading to Yela.");
                    tokio::task::spawn_blocking(move || drop(sp)).await?;
                }
            }
        }
        other => return Ok(Some(other)),
    }
    Ok(None)
}

/// Wait for one key or button press anywhere; `None` when Esc was pressed.
async fn capture() -> Result<Option<fleetcomms_input::Binding>> {
    let got = tokio::task::spawn_blocking(|| {
        fleetcomms_input::capture(std::time::Duration::from_secs(60))
    })
    .await??;
    Ok(match got {
        fleetcomms_input::Captured::Cancelled => None,
        fleetcomms_input::Captured::Pressed(b) => Some(b),
    })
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
    format!("[{room}] {}: {}  (#{}){pin}", m.author_name, text(m), m.id)
}

/// The message as one line of text; pictures show as a marker with their size.
pub fn text(m: &ChatMessage) -> String {
    match &m.picture {
        Some(p) if m.body.is_empty() => format!("[picture, {} KB]", p.bytes.div_ceil(1024)),
        Some(p) => format!("[picture, {} KB] {}", p.bytes.div_ceil(1024), m.body),
        None => m.body.clone(),
    }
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
        // Handled by `settings` before an API client is made.
        ChatCmd::Picture {
            room,
            file,
            caption,
        } => {
            let r = find_room(api, &room).await?;
            let bytes = std::fs::read(&file)
                .map_err(|e| anyhow::anyhow!("reading {}: {e}", file.display()))?;
            let m = api
                .chat_post_picture(&r.id, bytes, caption.join(" ").trim())
                .await?;
            println!("{}", line(&tag(&r), &m));
        }
        ChatCmd::SavePicture { id, file } => {
            let bytes = api.chat_picture(id).await?;
            std::fs::write(&file, &bytes)
                .map_err(|e| anyhow::anyhow!("writing {}: {e}", file.display()))?;
            println!(
                "Saved {} KB to {}.",
                bytes.len().div_ceil(1024),
                file.display()
            );
        }
        ChatCmd::Clear { room, pictures } => {
            let r = find_room(api, &room).await?;
            let n = api.chat_clear(&r.id, pictures).await?;
            println!(
                "Deleted {n} {} from {}.",
                if pictures { "pictures" } else { "messages" },
                r.name
            );
        }
        ChatCmd::Rules {
            room,
            members_write,
            member_pictures,
            picture_kb,
        } => {
            let r = find_room(api, &room).await?;
            let changed =
                members_write.is_some() || member_pictures.is_some() || picture_kb.is_some();
            let r = if changed {
                let req = UpdateChatRoomRequest {
                    members_may_post: members_write.map(|v| v == OnOff::On),
                    members_may_post_pictures: member_pictures.map(|v| v == OnOff::On),
                    max_picture_kb: picture_kb,
                    ..Default::default()
                };
                api.chat_update(&r.id, &req).await?
            } else {
                r
            };
            println!("{}:", r.name);
            println!(
                "  members {}",
                if r.members_may_post {
                    "write"
                } else {
                    "only read (admins write)"
                }
            );
            println!(
                "  pictures: {}, up to {} KB",
                if r.members_may_post_pictures {
                    "everyone who writes"
                } else {
                    "admins only"
                },
                r.max_picture_kb
            );
        }
        ChatCmd::Hotkey { .. }
        | ChatCmd::Canned { .. }
        | ChatCmd::Speak { .. }
        | ChatCmd::OverlaySeconds { .. } => {
            Box::pin(settings(cmd)).await?;
        }
    }
    Ok(())
}

/// Room names by id, refreshed when rooms change.
pub struct Names(HashMap<String, ChatRoom>);

impl Names {
    pub async fn load(api: &mut Api) -> Result<Self> {
        Ok(Self::from_rooms(api.chat_rooms().await?))
    }

    pub fn from_rooms(rooms: Vec<ChatRoom>) -> Self {
        Self(rooms.into_iter().map(|r| (r.id.clone(), r)).collect())
    }

    pub fn get(&self, id: &str) -> Option<&ChatRoom> {
        self.0.get(id)
    }

    pub fn rooms(&self) -> impl Iterator<Item = &ChatRoom> {
        self.0.values()
    }
}

async fn tail(api: &mut Api) -> Result<()> {
    let mut names = Names::load(api).await?;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (url, token) = api.events_endpoint().await?;
    let mut task = events::spawn(api, &url, &token, tx.clone()).await?;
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
                    task = events::spawn(api, &url, &token, tx.clone()).await?;
                }
            },
            _ = tokio::signal::ctrl_c() => break,
        }
    }
    task.abort();
    Ok(())
}
