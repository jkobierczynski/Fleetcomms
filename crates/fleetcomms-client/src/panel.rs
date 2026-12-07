//! The Fleet command admin panel: a window with one column per group of a
//! channel. Drag people between columns to move them; each person and group
//! has a menu for leads, mutes, kicks, locks and the rest. The panel follows
//! the server's events, so it shows moves made by others within a second.
//!
//! On the right is the chat: the channel's chats (command, channel, groups),
//! direct messages, ad-hoc groups and the org chats, with pin, delete, slow
//! mode and archive for the chats you run.
//!
//! The window runs on the main thread; a tokio task owns the API client and
//! does every request, so the window never waits on the network.

use crate::api::Api;
use crate::events::{self, Update};
use anyhow::Result;
use eframe::egui;
use fleetcomms_proto::{
    AppRole, ChatKind, ChatMessage, ChatRoom, CreateTemplateRequest, GroupKind, Roster,
    ServerEvent, Template, TemplateGroup, UpdateChannelRequest, UpdateChatRoomRequest,
    UpdateGroupRequest, UserInfo, UserSummary,
};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;

/// What the window asks the worker to do.
#[derive(Debug, Clone)]
enum Cmd {
    Refresh,
    Assign {
        user: String,
        group: String,
    },
    Unassign {
        user: String,
    },
    /// `what` is leads, commanders, mute or kick.
    Flag {
        what: &'static str,
        user: String,
        on: bool,
    },
    UpdateGroup {
        group: String,
        req: UpdateGroupRequest,
    },
    DeleteGroup {
        group: String,
    },
    AddGroup {
        name: String,
        command_net: bool,
    },
    SaveTemplate {
        name: String,
    },
    ApplyTemplate {
        id: String,
    },
    ChatOpen {
        room: String,
    },
    ChatSend {
        room: String,
        text: String,
    },
    ChatPin {
        id: i64,
        on: bool,
    },
    ChatDelete {
        id: i64,
    },
    ChatUpdate {
        room: String,
        req: UpdateChatRoomRequest,
    },
    /// Post a picture file.
    ChatPicture {
        room: String,
        path: PathBuf,
        caption: String,
    },
    /// Choose a picture with the system file dialog, then post it.
    ChatPickPicture {
        room: String,
        caption: String,
    },
    ChatClear {
        room: String,
        pictures_only: bool,
    },
    /// Fetch and decode a picture for display.
    LoadPicture {
        id: i64,
    },
    UpdateChannel {
        req: UpdateChannelRequest,
    },
    SetAway {
        away: bool,
    },
}

impl Cmd {
    fn is_chat(&self) -> bool {
        matches!(
            self,
            Cmd::ChatOpen { .. }
                | Cmd::ChatSend { .. }
                | Cmd::ChatPin { .. }
                | Cmd::ChatDelete { .. }
                | Cmd::ChatUpdate { .. }
                | Cmd::ChatPicture { .. }
                | Cmd::ChatPickPicture { .. }
                | Cmd::ChatClear { .. }
                | Cmd::LoadPicture { .. }
        )
    }
}

/// What the worker last fetched, and how the last request went.
#[derive(Default)]
struct Shared {
    roster: Option<Roster>,
    users: Vec<UserSummary>,
    templates: Vec<Template>,
    status: String,
    error: Option<String>,
    live: bool,
    /// Chats shown in the panel (this channel's, direct, ad-hoc and org-wide).
    rooms: Vec<ChatRoom>,
    chat_room: Option<String>,
    /// The open chat's latest messages, oldest first.
    messages: Vec<ChatMessage>,
    /// Chats with messages not seen yet.
    unread: HashSet<String>,
    /// Decoded pictures by message id, ready to draw.
    pictures: HashMap<i64, Picture>,
}

#[derive(Clone)]
enum Picture {
    Ready(Arc<egui::ColorImage>),
    Failed(String),
}

/// Pictures are shown at most this wide; larger ones are scaled down once.
const PICTURE_WIDTH: u32 = 480;

/// Decode a picture and shrink it for the chat pane.
fn decode_picture(bytes: &[u8]) -> Result<egui::ColorImage> {
    let img = image::load_from_memory(bytes)?;
    let img = if img.width() > PICTURE_WIDTH {
        img.thumbnail(PICTURE_WIDTH, PICTURE_WIDTH * 4)
    } else {
        img
    };
    let rgba = img.to_rgba8();
    Ok(egui::ColorImage::from_rgba_unmultiplied(
        [rgba.width() as usize, rgba.height() as usize],
        rgba.as_raw(),
    ))
}

/// What is dragged: a person.
struct Drag {
    user_id: String,
    from_group: Option<String>,
}

pub async fn run(mut api: Api, channel_id: String, channel_name: String) -> Result<()> {
    let me = api.user().ok_or_else(|| anyhow::anyhow!("no user"))?;
    // Fail early (wrong channel, no access) instead of opening an empty window.
    api.roster(&channel_id).await?;

    let runtime = tokio::runtime::Handle::current();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(format!("Fleetcomms admin: {channel_name}"))
            .with_inner_size([1450.0, 720.0]),
        ..Default::default()
    };
    let title = format!("Fleetcomms admin: {channel_name}");
    // The window blocks this thread until it is closed; the worker runs on the runtime.
    tokio::task::block_in_place(move || {
        eframe::run_native(
            &title,
            options,
            Box::new(move |cc| {
                Ok(Box::new(Standalone(Panel::new(
                    api,
                    me,
                    channel_id,
                    cc.egui_ctx.clone(),
                    &runtime,
                ))))
            }),
        )
    })
    .map_err(|e| anyhow::anyhow!("could not open the window: {e}"))
}

/// `fleetcomms panel`: the panel as its own window.
struct Standalone(Panel);

impl eframe::App for Standalone {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.0.show(ui, false, &mut |_| {}, &mut |_, _| {});
    }
}

impl Panel {
    /// A panel for one channel; its worker runs on `runtime` until the panel
    /// is dropped.
    pub fn new(
        api: Api,
        me: UserInfo,
        channel_id: String,
        ctx: egui::Context,
        runtime: &tokio::runtime::Handle,
    ) -> Self {
        let shared = Arc::new(Mutex::new(Shared::default()));
        let (tx, rx) = mpsc::unbounded_channel();
        let _ = tx.send(Cmd::Refresh);
        runtime.spawn(worker(api, channel_id.clone(), shared.clone(), rx, ctx));
        Panel {
            me,
            channel_id,
            shared,
            tx,
            filter: String::new(),
            new_group: String::new(),
            new_group_command: false,
            template_name: String::new(),
            template_pick: None,
            renaming: HashMap::new(),
            confirm_dissolve: None,
            chat_text: String::new(),
            textures: HashMap::new(),
            requested: HashSet::new(),
            confirm_clear: None,
            picture_kb: None,
            overlay_secs: crate::config::Config::load()
                .map(|c| c.chat.overlay_secs)
                .unwrap_or(10),
        }
    }

    pub fn channel_id(&self) -> &str {
        &self.channel_id
    }

    /// The channel as last fetched, for the app's voice controls.
    pub fn roster(&self) -> Option<Roster> {
        self.shared.lock().expect("panel state").roster.clone()
    }
}

// --- worker ----------------------------------------------------------------------

async fn worker(
    mut api: Api,
    channel_id: String,
    shared: Arc<Mutex<Shared>>,
    mut rx: mpsc::UnboundedReceiver<Cmd>,
    ctx: egui::Context,
) {
    let (up_tx, mut updates) = mpsc::unbounded_channel();
    let mut events_task = None;
    let mut retry_at = Some(tokio::time::Instant::now());
    let mut delay = Duration::from_secs(2);
    let set = |f: &dyn Fn(&mut Shared)| {
        f(&mut shared.lock().expect("panel state"));
        ctx.request_repaint();
    };
    load_rooms(&mut api, &channel_id, &shared).await;
    load_history(&mut api, &shared).await;
    ctx.request_repaint();
    loop {
        tokio::select! {
            cmd = rx.recv() => {
                let Some(cmd) = cmd else { break };
                if cmd.is_chat() {
                    if let Err(e) = run_chat(&mut api, &channel_id, &shared, cmd).await {
                        let msg = format!("{e:#}");
                        set(&|s: &mut Shared| s.error = Some(msg.clone()));
                    }
                    ctx.request_repaint();
                    continue;
                }
                let result = run_cmd(&mut api, &channel_id, cmd).await;
                match result {
                    Ok(done) => set(&|s: &mut Shared| {
                        s.error = None;
                        if !done.is_empty() {
                            s.status = done.clone();
                        }
                    }),
                    Err(e) => {
                        let msg = format!("{e:#}");
                        set(&|s: &mut Shared| s.error = Some(msg.clone()));
                    }
                }
                refresh(&mut api, &channel_id, &shared, &ctx).await;
            }
            up = updates.recv() => match up {
                Some(Update::Event(ServerEvent::PlanChanged { channel_id: c })) if c == channel_id => {
                    refresh(&mut api, &channel_id, &shared, &ctx).await;
                }
                Some(Update::Event(ServerEvent::Chat { message })) => {
                    {
                        let mut s = shared.lock().expect("panel state");
                        if s.chat_room.as_deref() == Some(message.room_id.as_str()) {
                            if !s.messages.iter().any(|m| m.id == message.id) {
                                s.messages.push(message);
                                let extra = s.messages.len().saturating_sub(HISTORY as usize);
                                s.messages.drain(..extra);
                            }
                        } else if s.rooms.iter().any(|r| r.id == message.room_id) {
                            s.unread.insert(message.room_id);
                        }
                    }
                    ctx.request_repaint();
                }
                Some(Update::Event(ServerEvent::ChatChanged { room_id })) => {
                    let open = shared.lock().expect("panel state").chat_room.clone();
                    if open.as_deref() == Some(room_id.as_str()) {
                        load_history(&mut api, &shared).await;
                    }
                    load_rooms(&mut api, &channel_id, &shared).await;
                    ctx.request_repaint();
                }
                Some(Update::Event(ServerEvent::Away { .. })) => {
                    refresh(&mut api, &channel_id, &shared, &ctx).await;
                }
                Some(Update::Event(ServerEvent::ChatRoomsChanged)) => {
                    load_rooms(&mut api, &channel_id, &shared).await;
                    load_history(&mut api, &shared).await;
                    ctx.request_repaint();
                }
                Some(Update::Event(_)) => {}
                Some(Update::Closed) | None => {
                    events_task = None;
                    set(&|s: &mut Shared| s.live = false);
                    retry_at = Some(tokio::time::Instant::now() + delay);
                }
            },
            _ = async {
                match retry_at {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            } => {
                retry_at = None;
                let opened = match api.events_endpoint().await {
                    Ok((url, token)) => events::spawn(&api, &url, &token, up_tx.clone()).await,
                    Err(e) => Err(e),
                };
                match opened {
                    Ok(t) => {
                        events_task = Some(t);
                        delay = Duration::from_secs(2);
                        set(&|s: &mut Shared| s.live = true);
                        refresh(&mut api, &channel_id, &shared, &ctx).await;
                        // Messages may have arrived while the socket was down.
                        load_rooms(&mut api, &channel_id, &shared).await;
                        load_history(&mut api, &shared).await;
                        ctx.request_repaint();
                    }
                    Err(e) => {
                        tracing::debug!(error = %e, "events socket");
                        delay = (delay * 2).min(Duration::from_secs(60));
                        retry_at = Some(tokio::time::Instant::now() + delay);
                    }
                }
            }
        }
    }
    if let Some(t) = events_task {
        t.abort();
    }
}

async fn refresh(
    api: &mut Api,
    channel_id: &str,
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
) {
    let roster = api.roster(channel_id).await;
    // Only Fleet command and Org admins may list accounts and templates.
    let users = api.users().await.unwrap_or_default();
    let templates = api.templates().await.unwrap_or_default();
    {
        let mut s = shared.lock().expect("panel state");
        match roster {
            Ok(r) => s.roster = Some(r),
            Err(e) => s.error = Some(format!("{e:#}")),
        }
        s.users = users;
        s.templates = templates;
    }
    ctx.request_repaint();
}

/// How many messages the chat pane keeps.
const HISTORY: u32 = 100;

/// The order chats are listed in: this channel's first.
fn chat_rank(r: &ChatRoom) -> (u8, String) {
    let k = match r.kind {
        ChatKind::Command => 0,
        ChatKind::Channel => 1,
        ChatKind::Group => 2,
        ChatKind::Adhoc => 3,
        ChatKind::Direct => 4,
        ChatKind::Org => 5,
        ChatKind::Announcements => 6,
    };
    (k, r.name.to_lowercase())
}

/// The chat to open first: the command chat if you can read it, else the
/// channel's.
fn default_chat(rooms: &[ChatRoom], channel_id: &str) -> Option<String> {
    [format!("k_{channel_id}"), format!("c_{channel_id}")]
        .into_iter()
        .find(|id| rooms.iter().any(|r| &r.id == id))
        .or_else(|| rooms.first().map(|r| r.id.clone()))
}

async fn load_rooms(api: &mut Api, channel_id: &str, shared: &Arc<Mutex<Shared>>) {
    let Ok(all) = api.chat_rooms().await else {
        return; // Chat is optional; the roster still works.
    };
    let mut rooms: Vec<ChatRoom> = all
        .into_iter()
        .filter(|r| crate::voice::chat_relevant(r, channel_id))
        .collect();
    rooms.sort_by_key(chat_rank);
    let mut s = shared.lock().expect("panel state");
    s.unread.retain(|id| rooms.iter().any(|r| &r.id == id));
    if s.chat_room
        .as_ref()
        .is_none_or(|id| !rooms.iter().any(|r| &r.id == id))
    {
        s.chat_room = default_chat(&rooms, channel_id);
        s.messages.clear();
    }
    s.rooms = rooms;
}

async fn load_history(api: &mut Api, shared: &Arc<Mutex<Shared>>) {
    let Some(room) = shared.lock().expect("panel state").chat_room.clone() else {
        return;
    };
    let got = api.chat_history(&room, HISTORY, false).await;
    let mut s = shared.lock().expect("panel state");
    if s.chat_room.as_deref() != Some(room.as_str()) {
        return; // Another chat was opened meanwhile.
    }
    match got {
        Ok(m) => s.messages = m,
        Err(e) => s.error = Some(format!("{e:#}")),
    }
}

async fn run_chat(
    api: &mut Api,
    channel_id: &str,
    shared: &Arc<Mutex<Shared>>,
    cmd: Cmd,
) -> Result<()> {
    match cmd {
        Cmd::ChatOpen { room } => {
            {
                let mut s = shared.lock().expect("panel state");
                s.unread.remove(&room);
                s.chat_room = Some(room);
                s.messages.clear();
            }
            if shared.lock().expect("panel state").rooms.is_empty() {
                load_rooms(api, channel_id, shared).await;
            }
            load_history(api, shared).await;
        }
        Cmd::ChatSend { room, text } => {
            // The message comes back through the live updates.
            let m = api.chat_post(&room, &text).await?;
            let mut s = shared.lock().expect("panel state");
            s.error = None;
            if s.chat_room.as_deref() == Some(room.as_str())
                && !s.messages.iter().any(|x| x.id == m.id)
            {
                s.messages.push(m);
            }
        }
        Cmd::ChatPin { id, on } => {
            api.chat_pin(id, on).await?;
            load_history(api, shared).await;
        }
        Cmd::ChatDelete { id } => {
            api.chat_delete(id).await?;
            load_history(api, shared).await;
        }
        Cmd::ChatUpdate { room, req } => {
            api.chat_update(&room, &req).await?;
            load_rooms(api, channel_id, shared).await;
        }
        Cmd::ChatPicture {
            room,
            path,
            caption,
        } => {
            let bytes = tokio::fs::read(&path)
                .await
                .map_err(|e| anyhow::anyhow!("reading {}: {e}", path.display()))?;
            let m = api.chat_post_picture(&room, bytes, caption.trim()).await?;
            let mut s = shared.lock().expect("panel state");
            s.error = None;
            s.status = "Picture posted.".into();
            if s.chat_room.as_deref() == Some(room.as_str())
                && !s.messages.iter().any(|x| x.id == m.id)
            {
                s.messages.push(m);
            }
        }
        Cmd::ChatPickPicture { room, caption } => {
            if let Some(path) = pick_picture().await? {
                Box::pin(run_chat(
                    api,
                    channel_id,
                    shared,
                    Cmd::ChatPicture {
                        room,
                        path,
                        caption,
                    },
                ))
                .await?;
            }
        }
        Cmd::ChatClear {
            room,
            pictures_only,
        } => {
            let n = api.chat_clear(&room, pictures_only).await?;
            shared.lock().expect("panel state").status = format!(
                "Deleted {n} {}.",
                if pictures_only {
                    "pictures"
                } else {
                    "messages"
                }
            );
            load_history(api, shared).await;
        }
        Cmd::LoadPicture { id } => {
            let pic = match api.chat_picture(id).await {
                Ok(bytes) => {
                    match tokio::task::spawn_blocking(move || decode_picture(&bytes)).await? {
                        Ok(img) => Picture::Ready(Arc::new(img)),
                        Err(e) => Picture::Failed(format!("cannot show this picture: {e}")),
                    }
                }
                Err(e) => Picture::Failed(format!("{e:#}")),
            };
            shared.lock().expect("panel state").pictures.insert(id, pic);
        }
        _ => {}
    }
    Ok(())
}

/// The system file dialog for a picture (Windows).
#[cfg(windows)]
async fn pick_picture() -> Result<Option<PathBuf>> {
    Ok(tokio::task::spawn_blocking(|| {
        rfd::FileDialog::new()
            .set_title("Post a picture")
            .add_filter("Pictures", &["png", "jpg", "jpeg", "gif", "webp"])
            .pick_file()
    })
    .await?)
}

#[cfg(not(windows))]
async fn pick_picture() -> Result<Option<PathBuf>> {
    anyhow::bail!("drop the picture file on this window instead")
}

/// Do one change; returns a line for the status bar.
async fn run_cmd(api: &mut Api, channel_id: &str, cmd: Cmd) -> Result<String> {
    Ok(match cmd {
        Cmd::Refresh => String::new(),
        Cmd::Assign { user, group } => {
            api.assign(channel_id, &user, &group).await?;
            "Moved.".into()
        }
        Cmd::Unassign { user } => {
            api.unassign(channel_id, &user).await?;
            "Taken out of their group.".into()
        }
        Cmd::Flag { what, user, on } => {
            api.flag(channel_id, what, &user, on).await?;
            match (what, on) {
                ("leads", true) => "Lead appointed.",
                ("leads", false) => "Lead removed.",
                ("commanders", true) => "Now runs this channel.",
                ("commanders", false) => "No longer runs this channel.",
                ("mute", true) => "Muted.",
                ("mute", false) => "Unmuted.",
                ("kick", true) => "Kicked.",
                _ => "Done.",
            }
            .into()
        }
        Cmd::UpdateGroup { group, req } => {
            let g = api.update_group(&group, &req).await?;
            format!("Updated {}.", g.name)
        }
        Cmd::DeleteGroup { group } => {
            api.delete_group(&group).await?;
            "Group dissolved.".into()
        }
        Cmd::AddGroup { name, command_net } => {
            let kind = if command_net {
                GroupKind::Command
            } else {
                GroupKind::Squad
            };
            let g = api.create_group(channel_id, &name, false, kind).await?;
            format!("Added {}.", g.name)
        }
        Cmd::SaveTemplate { name } => {
            let roster = api.roster(channel_id).await?;
            let groups = roster
                .channel
                .groups
                .iter()
                .map(|g| TemplateGroup {
                    name: g.name.clone(),
                    kind: g.kind,
                })
                .collect();
            let t = api
                .save_template(&CreateTemplateRequest { name, groups })
                .await?;
            format!("Saved template {}.", t.name)
        }
        Cmd::ApplyTemplate { id } => {
            let added = api.apply_template(channel_id, &id).await?;
            format!("Added {} groups.", added.len())
        }
        Cmd::UpdateChannel { req } => {
            let ch = api.update_channel(channel_id, &req).await?;
            if ch.voice_activation {
                "Voice activation allowed in this channel.".into()
            } else {
                "Push-to-talk only in this channel.".into()
            }
        }
        Cmd::SetAway { away } => {
            api.set_away(away).await?;
            if away {
                "You are away.".into()
            } else {
                "You are back.".into()
            }
        }
        // Chat commands go through run_chat.
        _ => String::new(),
    })
}

// --- window ----------------------------------------------------------------------

pub struct Panel {
    me: UserInfo,
    channel_id: String,
    shared: Arc<Mutex<Shared>>,
    tx: mpsc::UnboundedSender<Cmd>,
    filter: String,
    new_group: String,
    new_group_command: bool,
    template_name: String,
    template_pick: Option<String>,
    /// Group id -> name being typed.
    renaming: HashMap<String, String>,
    /// Group id whose Dissolve was clicked once.
    confirm_dissolve: Option<String>,
    /// The chat message being typed.
    chat_text: String,
    /// Pictures uploaded to the GPU, by message id.
    textures: HashMap<i64, egui::TextureHandle>,
    /// Pictures asked for.
    requested: HashSet<i64>,
    /// Clear was clicked once: Some(pictures only).
    confirm_clear: Option<bool>,
    /// The picture limit being edited, in KB.
    picture_kb: Option<u32>,
    /// How long chat lines stay in this PC's overlay.
    overlay_secs: u32,
}

const COLUMN: f32 = 210.0;

/// Columns fill the window's height, so the whole column is a drop target.
fn column_height(ui: &egui::Ui) -> f32 {
    (ui.available_height() - 30.0).max(240.0)
}

impl Panel {
    fn send(&self, cmd: Cmd) {
        let _ = self.tx.send(cmd);
    }

    fn person_menu(
        &self,
        ui: &mut egui::Ui,
        user: &str,
        role: AppRole,
        lead: Option<bool>,
        muted: bool,
    ) {
        ui.menu_button("...", |ui| {
            if let Some(lead) = lead {
                let label = if lead {
                    "Remove as lead"
                } else {
                    "Make group lead"
                };
                if ui.button(label).clicked() {
                    self.send(Cmd::Flag {
                        what: "leads",
                        user: user.into(),
                        on: !lead,
                    });
                    ui.close();
                }
                let label = if muted {
                    "Unmute"
                } else {
                    "Mute (listen only)"
                };
                if ui.button(label).clicked() {
                    self.send(Cmd::Flag {
                        what: "mute",
                        user: user.into(),
                        on: !muted,
                    });
                    ui.close();
                }
                if ui.button("Take out of group").clicked() {
                    self.send(Cmd::Unassign { user: user.into() });
                    ui.close();
                }
                if ui.button("Kick from channel").clicked() {
                    self.send(Cmd::Flag {
                        what: "kick",
                        user: user.into(),
                        on: true,
                    });
                    ui.close();
                }
            }
            // Only Org admins appoint who runs a channel, and only Fleet command can.
            if self.me.role == AppRole::OrgAdmin && role >= AppRole::FleetCommand {
                if lead.is_some() {
                    ui.separator();
                }
                if ui.button("Let them run this channel").clicked() {
                    self.send(Cmd::Flag {
                        what: "commanders",
                        user: user.into(),
                        on: true,
                    });
                    ui.close();
                }
                if ui.button("Stop them running this channel").clicked() {
                    self.send(Cmd::Flag {
                        what: "commanders",
                        user: user.into(),
                        on: false,
                    });
                    ui.close();
                }
            }
        });
    }

    /// Whether you run this channel: Org admins, and Fleet command appointed to it.
    fn runs(&self, s: &Shared) -> bool {
        self.me.role == AppRole::OrgAdmin
            || (self.me.role >= AppRole::FleetCommand
                && s.roster
                    .as_ref()
                    .is_some_and(|r| r.commanders.contains(&self.me.id)))
    }

    fn top_bar(&mut self, ui: &mut egui::Ui, s: &Shared, runs: bool, embedded: bool) {
        ui.horizontal(|ui| {
            let name = s
                .roster
                .as_ref()
                .map(|r| r.channel.name.as_str())
                .unwrap_or("...");
            ui.heading(name);
            ui.label(if s.live {
                "live"
            } else {
                "not live: reconnecting"
            });
            if ui.button("Refresh").clicked() {
                self.send(Cmd::Refresh);
            }
            if let Some(r) = &s.roster
                && !runs
            {
                ui.label(if r.channel.voice_activation {
                    "voice activation allowed"
                } else {
                    "push-to-talk only"
                });
            }
            if let Some(r) = &s.roster
                && runs
            {
                let mut vox = r.channel.voice_activation;
                if ui
                    .checkbox(&mut vox, "voice activation allowed")
                    .on_hover_text(
                        "Off: push-to-talk only in this channel. On: members may also \
                         transmit by speaking, above their own threshold.",
                    )
                    .changed()
                {
                    self.send(Cmd::UpdateChannel {
                        req: UpdateChannelRequest {
                            voice_activation: Some(vox),
                        },
                    });
                }
            }
            // The app window has its own away box.
            if !embedded {
                let mut away = s
                    .users
                    .iter()
                    .find(|u| u.id == self.me.id)
                    .map(|u| u.away)
                    .or_else(|| {
                        s.roster.as_ref().and_then(|r| {
                            r.members
                                .iter()
                                .find(|m| m.user_id == self.me.id)
                                .map(|m| m.away)
                        })
                    })
                    .unwrap_or(false);
                if ui
                    .checkbox(&mut away, "I'm away")
                    .on_hover_text("Others see \"away\" next to your name")
                    .changed()
                {
                    self.send(Cmd::SetAway { away });
                }
            }
            if !runs {
                return;
            }
            ui.separator();
            ui.label("New group:");
            ui.add(egui::TextEdit::singleline(&mut self.new_group).desired_width(140.0));
            ui.checkbox(&mut self.new_group_command, "command net");
            if ui.button("Add").clicked() && !self.new_group.trim().is_empty() {
                self.send(Cmd::AddGroup {
                    name: self.new_group.trim().to_string(),
                    command_net: self.new_group_command,
                });
                self.new_group.clear();
                self.new_group_command = false;
            }
        });
        if runs {
            self.templates_row(ui, s);
        }
        if let Some(r) = &s.roster
            && !r.commanders.is_empty()
        {
            let names: Vec<String> = r
                .commanders
                .iter()
                .map(|id| {
                    s.users
                        .iter()
                        .find(|u| &u.id == id)
                        .map(|u| u.display_name.clone())
                        .or_else(|| {
                            r.members
                                .iter()
                                .find(|m| &m.user_id == id)
                                .map(|m| m.display_name.clone())
                        })
                        .unwrap_or_else(|| id.clone())
                })
                .collect();
            ui.label(format!("Run by {} (and every Org admin)", names.join(", ")));
        }
        match &s.error {
            Some(e) => ui.colored_label(egui::Color32::from_rgb(230, 90, 90), e),
            None => ui.label(&s.status),
        };
    }

    fn templates_row(&mut self, ui: &mut egui::Ui, s: &Shared) {
        ui.horizontal(|ui| {
            ui.label("Template:");
            let picked = self
                .template_pick
                .as_ref()
                .and_then(|id| s.templates.iter().find(|t| &t.id == id))
                .map(|t| t.name.clone())
                .unwrap_or_else(|| "choose...".into());
            egui::ComboBox::from_id_salt("template")
                .selected_text(picked)
                .show_ui(ui, |ui| {
                    for t in &s.templates {
                        let groups: Vec<&str> = t.groups.iter().map(|g| g.name.as_str()).collect();
                        ui.selectable_value(&mut self.template_pick, Some(t.id.clone()), &t.name)
                            .on_hover_text(groups.join(", "));
                    }
                });
            if ui.button("Apply").clicked()
                && let Some(id) = &self.template_pick
            {
                self.send(Cmd::ApplyTemplate { id: id.clone() });
            }
            ui.separator();
            ui.label("Save these groups as:");
            ui.add(egui::TextEdit::singleline(&mut self.template_name).desired_width(140.0));
            if ui.button("Save").clicked() && !self.template_name.trim().is_empty() {
                self.send(Cmd::SaveTemplate {
                    name: self.template_name.trim().to_string(),
                });
                self.template_name.clear();
            }
        });
    }

    /// A group's column as members see it: who is in it, and the app's
    /// join and listen buttons.
    fn group_view(&self, ui: &mut egui::Ui, s: &Shared, gi: usize, extra: GroupExtra) {
        let Some(r) = s.roster.as_ref() else { return };
        let g = &r.channel.groups[gi];
        let height = column_height(ui);
        egui::Frame::group(ui.style())
            .inner_margin(6.0)
            .show(ui, |ui| {
                ui.set_width(COLUMN);
                ui.set_min_height(height);
                ui.horizontal(|ui| {
                    ui.strong(&g.name);
                    if g.kind == GroupKind::Command {
                        ui.label("command net");
                    }
                    if g.locked {
                        ui.label("locked");
                    }
                });
                extra(ui, g);
                ui.separator();
                let members: Vec<_> = r.members.iter().filter(|m| m.group_id == g.id).collect();
                if members.is_empty() {
                    ui.weak("Nobody yet");
                }
                for m in members {
                    ui.label(member_text(m)).on_hover_text(m.role.to_string());
                }
            });
    }

    fn group_column(
        &mut self,
        ui: &mut egui::Ui,
        s: &Shared,
        gi: usize,
        extra: GroupExtra,
    ) -> Option<Cmd> {
        let r = s.roster.as_ref()?;
        let g = &r.channel.groups[gi];
        let mut out = None;
        let mut close_rename = false;
        let height = column_height(ui);
        let frame = egui::Frame::group(ui.style()).inner_margin(6.0);
        let (_, dropped) = ui.dnd_drop_zone::<Drag, ()>(frame, |ui| {
            ui.set_width(COLUMN);
            ui.set_min_height(height);
            ui.horizontal(|ui| {
                ui.strong(&g.name);
                if g.kind == GroupKind::Command {
                    ui.label("command net");
                }
                if g.locked {
                    ui.label("locked");
                }
            });
            ui.horizontal(|ui| {
                let lock = if g.locked { "Unlock" } else { "Lock" };
                if ui
                    .small_button(lock)
                    .on_hover_text("Locked groups only take people Fleet command assigns")
                    .clicked()
                {
                    out = Some(Cmd::UpdateGroup {
                        group: g.id.clone(),
                        req: UpdateGroupRequest {
                            locked: Some(!g.locked),
                            ..Default::default()
                        },
                    });
                }
                ui.menu_button("More", |ui| {
                    let mon = if g.monitor_allowed {
                        "Stop others monitoring"
                    } else {
                        "Allow monitoring"
                    };
                    if ui.button(mon).clicked() {
                        out = Some(Cmd::UpdateGroup {
                            group: g.id.clone(),
                            req: UpdateGroupRequest {
                                monitor_allowed: Some(!g.monitor_allowed),
                                ..Default::default()
                            },
                        });
                        ui.close();
                    }
                    let guests = if g.guests_may_talk {
                        "Guests listen only"
                    } else {
                        "Guests may talk"
                    };
                    if ui.button(guests).clicked() {
                        out = Some(Cmd::UpdateGroup {
                            group: g.id.clone(),
                            req: UpdateGroupRequest {
                                guests_may_talk: Some(!g.guests_may_talk),
                                ..Default::default()
                            },
                        });
                        ui.close();
                    }
                    if ui.button("Rename").clicked() {
                        self.renaming.insert(g.id.clone(), g.name.clone());
                        ui.close();
                    }
                    if ui.button("Dissolve").clicked() {
                        self.confirm_dissolve = Some(g.id.clone());
                        ui.close();
                    }
                });
            });
            if let Some(name) = self.renaming.get_mut(&g.id) {
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(name).desired_width(120.0));
                    if ui.small_button("OK").clicked() {
                        out = Some(Cmd::UpdateGroup {
                            group: g.id.clone(),
                            req: UpdateGroupRequest {
                                name: Some(name.trim().to_string()),
                                ..Default::default()
                            },
                        });
                        close_rename = true;
                    }
                    if ui.small_button("Cancel").clicked() {
                        close_rename = true;
                    }
                });
            }
            extra(ui, g);
            if self.confirm_dissolve.as_deref() == Some(g.id.as_str()) {
                ui.horizontal(|ui| {
                    ui.colored_label(egui::Color32::from_rgb(230, 150, 60), "Dissolve?");
                    if ui.small_button("Yes").clicked() {
                        out = Some(Cmd::DeleteGroup {
                            group: g.id.clone(),
                        });
                        self.confirm_dissolve = None;
                    }
                    if ui.small_button("No").clicked() {
                        self.confirm_dissolve = None;
                    }
                });
            }
            ui.separator();
            let members: Vec<_> = r.members.iter().filter(|m| m.group_id == g.id).collect();
            if members.is_empty() {
                ui.weak("Drop people here");
            }
            for m in members {
                ui.horizontal(|ui| {
                    let text = member_text(m);
                    ui.dnd_drag_source(
                        egui::Id::unique(("member", &m.user_id)),
                        Drag {
                            user_id: m.user_id.clone(),
                            from_group: Some(g.id.clone()),
                        },
                        |ui| ui.label(text),
                    )
                    .response
                    .on_hover_text(format!("{} ({}). Drag to move.", m.display_name, m.role));
                    self.person_menu(ui, &m.user_id, m.role, Some(m.is_lead), m.muted);
                });
            }
        });
        if let Some(d) = dropped
            && d.from_group.as_deref() != Some(g.id.as_str())
        {
            out = Some(Cmd::Assign {
                user: d.user_id.clone(),
                group: g.id.clone(),
            });
        }
        // A rename that was sent or cancelled closes its editor.
        if close_rename {
            self.renaming.remove(&g.id);
        }
        out
    }

    fn unassigned_column(&mut self, ui: &mut egui::Ui, s: &Shared) -> Option<Cmd> {
        let r = s.roster.as_ref()?;
        let mut out = None;
        let height = column_height(ui);
        let frame = egui::Frame::group(ui.style()).inner_margin(6.0);
        let (_, dropped) = ui.dnd_drop_zone::<Drag, ()>(frame, |ui| {
            ui.set_width(COLUMN);
            ui.set_min_height(height);
            ui.strong("Not in a group");
            ui.add(
                egui::TextEdit::singleline(&mut self.filter)
                    .hint_text("filter by name")
                    .desired_width(COLUMN - 10.0),
            );
            ui.separator();
            if s.users.is_empty() {
                ui.weak("No accounts to show.");
            }
            let filter = self.filter.to_lowercase();
            egui::ScrollArea::vertical()
                .id_salt("unassigned")
                .max_height(500.0)
                .show(ui, |ui| {
                    for u in s.users.iter().filter(|u| {
                        !r.members.iter().any(|m| m.user_id == u.id)
                            && u.display_name.to_lowercase().contains(&filter)
                    }) {
                        ui.horizontal(|ui| {
                            ui.dnd_drag_source(
                                egui::Id::unique(("user", &u.id)),
                                Drag {
                                    user_id: u.id.clone(),
                                    from_group: None,
                                },
                                |ui| {
                                    if u.away {
                                        ui.label(format!("{}  (away)", u.display_name))
                                    } else {
                                        ui.label(&u.display_name)
                                    }
                                },
                            )
                            .response
                            .on_hover_text(format!("{}. Drag into a group.", u.role));
                            if self.me.role == AppRole::OrgAdmin && u.role >= AppRole::FleetCommand
                            {
                                self.person_menu(ui, &u.id, u.role, None, false);
                            }
                        });
                    }
                });
        });
        if let Some(d) = dropped
            && d.from_group.is_some()
        {
            out = Some(Cmd::Unassign {
                user: d.user_id.clone(),
            });
        }
        out
    }
}

/// A person in a group column, with lead, muted and away marks.
fn member_text(m: &fleetcomms_proto::Member) -> String {
    let mut text = m.display_name.clone();
    if m.is_lead {
        text = format!("{text}  (lead)");
    }
    if m.muted {
        text = format!("{text}  (muted)");
    }
    if m.away {
        text = format!("{text}  (away)");
    }
    text
}

/// Draws the app's buttons (join, move, listen) under a group's name.
pub type GroupExtra<'a> = &'a mut dyn FnMut(&mut egui::Ui, &fleetcomms_proto::Group);

/// A chat's name in the picker.
fn chat_label(r: &ChatRoom) -> String {
    match r.kind {
        ChatKind::Command => format!("Command: {}", r.name),
        ChatKind::Channel => format!("Channel: {}", r.name),
        ChatKind::Group => format!("Group: {}", r.name.rsplit(" / ").next().unwrap_or(&r.name)),
        ChatKind::Adhoc => format!("Ad-hoc: {}", r.name),
        ChatKind::Direct => format!("Direct: {}", r.name),
        ChatKind::Org | ChatKind::Announcements => r.name.clone(),
    }
}

const SLOW_STEPS: [u32; 5] = [0, 5, 15, 30, 60];

impl Panel {
    fn chat_pane(&mut self, ui: &mut egui::Ui, s: &Shared) -> Vec<Cmd> {
        let mut out = Vec::new();
        ui.add_space(4.0);
        ui.heading("Chat");
        if s.rooms.is_empty() {
            ui.weak("No chats to show.");
            return out;
        }
        let open = s
            .chat_room
            .as_ref()
            .and_then(|id| s.rooms.iter().find(|r| &r.id == id));
        let mut picked = s.chat_room.clone();
        let unread_mark = |r: &ChatRoom| {
            if s.unread.contains(&r.id) {
                format!("{}  (new)", chat_label(r))
            } else {
                chat_label(r)
            }
        };
        egui::ComboBox::from_id_salt("chat_room")
            .width(ui.available_width() - 8.0)
            .selected_text(open.map(chat_label).unwrap_or_else(|| "choose...".into()))
            .show_ui(ui, |ui| {
                for r in &s.rooms {
                    ui.selectable_value(&mut picked, Some(r.id.clone()), unread_mark(r));
                }
            });
        if picked != s.chat_room
            && let Some(room) = picked
        {
            out.push(Cmd::ChatOpen { room });
        }
        let others = s.unread.len();
        if others > 0 {
            ui.weak(format!(
                "New messages in {others} other chat{}",
                if others == 1 { "" } else { "s" }
            ));
        }
        let Some(room) = open else {
            return out;
        };
        if room.access.admin {
            egui::CollapsingHeader::new("Chat settings")
                .id_salt(("chat_settings", &room.id))
                .show(ui, |ui| self.chat_settings(ui, room, &mut out));
        }
        egui::CollapsingHeader::new("This PC")
            .id_salt("this_pc")
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label("Overlay chat lines stay");
                    let range = crate::config::OVERLAY_SECS;
                    let r = ui.add(
                        egui::DragValue::new(&mut self.overlay_secs)
                            .range(*range.start()..=*range.end())
                            .suffix(" s"),
                    );
                    if r.changed() {
                        let secs = self.overlay_secs;
                        let saved = crate::config::Config::load().and_then(|mut c| {
                            c.chat.overlay_secs = secs;
                            c.save()
                        });
                        if let Err(e) = saved {
                            self.shared.lock().expect("panel state").error = Some(format!("{e:#}"));
                        }
                    }
                })
                .response
                .on_hover_text("Used the next time you join voice");
            });
        let pinned: Vec<&ChatMessage> = s.messages.iter().filter(|m| m.pinned).collect();
        if !pinned.is_empty() {
            egui::CollapsingHeader::new(format!("Pinned ({})", pinned.len()))
                .id_salt("pinned")
                .show(ui, |ui| {
                    for m in pinned {
                        ui.label(format!("{}: {}", m.author_name, m.body));
                    }
                });
        }
        ui.separator();
        let can_post = room.access.post && !room.archived;
        let input_h = 64.0;
        egui::ScrollArea::vertical()
            .id_salt(("messages", &room.id))
            .stick_to_bottom(true)
            .auto_shrink([false, false])
            .max_height((ui.available_height() - input_h).max(80.0))
            .show(ui, |ui| {
                if s.messages.is_empty() {
                    ui.weak("No messages yet.");
                }
                for m in &s.messages {
                    let mine = m.author_id == self.me.id;
                    let resp = ui
                        .horizontal_wrapped(|ui| {
                            // Not selectable, so a right-click reaches the row's menu.
                            let name = egui::RichText::new(&m.author_name).strong();
                            let name = if mine {
                                name.color(egui::Color32::from_rgb(120, 200, 140))
                            } else {
                                name
                            };
                            ui.add(egui::Label::new(name).selectable(false));
                            if !m.body.is_empty() {
                                ui.add(egui::Label::new(&m.body).selectable(false).wrap());
                            }
                            if let Some(p) = &m.picture {
                                ui.weak(format!("picture, {} KB", p.bytes.div_ceil(1024)));
                            }
                            if m.pinned {
                                ui.weak("(pinned)");
                            }
                            // Chat admins remove any message or picture; everyone their own.
                            if (room.access.admin || mine)
                                && ui
                                    .small_button("x")
                                    .on_hover_text(if m.picture.is_some() {
                                        "Delete this picture"
                                    } else {
                                        "Delete this message"
                                    })
                                    .clicked()
                            {
                                out.push(Cmd::ChatDelete { id: m.id });
                            }
                        })
                        .response
                        .interact(egui::Sense::click());
                    if m.picture.is_some() {
                        self.picture(ui, s, m, &mut out);
                    }
                    if room.access.admin || mine {
                        let resp =
                            resp.on_hover_text("Right-click for pin and delete, or x to delete");
                        resp.context_menu(|ui| {
                            if room.access.admin {
                                let label = if m.pinned { "Unpin" } else { "Pin" };
                                if ui.button(label).clicked() {
                                    out.push(Cmd::ChatPin {
                                        id: m.id,
                                        on: !m.pinned,
                                    });
                                    ui.close();
                                }
                            }
                            let label = if m.picture.is_some() {
                                "Delete picture"
                            } else {
                                "Delete"
                            };
                            if ui.button(label).clicked() {
                                out.push(Cmd::ChatDelete { id: m.id });
                                ui.close();
                            }
                        });
                    }
                }
            });
        ui.separator();
        let hint = if can_post {
            "Message (Enter sends)"
        } else if room.archived {
            "Archived: read-only"
        } else if !room.members_may_post {
            "Only the chat's admins write here"
        } else {
            "You can read but not write here"
        };
        let edit = ui.add_enabled(
            can_post,
            egui::TextEdit::singleline(&mut self.chat_text)
                .hint_text(hint)
                .char_limit(fleetcomms_proto::MAX_CHAT_MESSAGE)
                .desired_width(ui.available_width()),
        );
        let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        ui.horizontal(|ui| {
            let clicked = ui
                .add_enabled(can_post, egui::Button::new("Send"))
                .clicked();
            let pics = room.access.pictures && !room.archived;
            let pick = ui
                .add_enabled(pics, egui::Button::new("Picture..."))
                .on_hover_text(format!(
                    "Post a picture (PNG, JPEG, GIF, WebP, up to {} KB); what you typed becomes \
                     its caption. You can also drop a picture file on this window.",
                    room.max_picture_kb
                ))
                .on_disabled_hover_text("Only the chat's admins post pictures here");
            if pick.clicked() {
                out.push(Cmd::ChatPickPicture {
                    room: room.id.clone(),
                    caption: std::mem::take(&mut self.chat_text).trim().to_string(),
                });
            }
            if (enter || clicked) && !self.chat_text.trim().is_empty() {
                out.push(Cmd::ChatSend {
                    room: room.id.clone(),
                    text: self.chat_text.trim().to_string(),
                });
                self.chat_text.clear();
                edit.request_focus();
            }
        });
        out
    }
}

impl Panel {
    /// Rules of the open chat, for its admins.
    fn chat_settings(&mut self, ui: &mut egui::Ui, room: &ChatRoom, out: &mut Vec<Cmd>) {
        let update = |req: UpdateChatRoomRequest| Cmd::ChatUpdate {
            room: room.id.clone(),
            req,
        };
        let mut write = room.members_may_post;
        if ui
            .checkbox(&mut write, "Members may write")
            .on_hover_text("Off: only the chat's admins write; members read")
            .changed()
        {
            out.push(update(UpdateChatRoomRequest {
                members_may_post: Some(write),
                ..Default::default()
            }));
        }
        let mut pics = room.members_may_post_pictures;
        if ui
            .checkbox(&mut pics, "Members may post pictures")
            .on_hover_text("Admins always may")
            .changed()
        {
            out.push(update(UpdateChatRoomRequest {
                members_may_post_pictures: Some(pics),
                ..Default::default()
            }));
        }
        ui.horizontal(|ui| {
            ui.label("Largest picture:");
            let kb = self.picture_kb.get_or_insert(room.max_picture_kb);
            ui.add(
                egui::DragValue::new(kb)
                    .range(1..=fleetcomms_proto::MAX_PICTURE_KB)
                    .speed(16)
                    .suffix(" KB"),
            );
            let kb = *kb;
            if kb != room.max_picture_kb && ui.small_button("Set").clicked() {
                out.push(update(UpdateChatRoomRequest {
                    max_picture_kb: Some(kb),
                    ..Default::default()
                }));
                self.picture_kb = None;
            }
        });
        ui.horizontal(|ui| {
            ui.label("Slow mode:");
            let mut slow = room.slow_mode_secs;
            egui::ComboBox::from_id_salt("slow")
                .width(70.0)
                .selected_text(if slow == 0 {
                    "off".to_string()
                } else {
                    format!("{slow}s")
                })
                .show_ui(ui, |ui| {
                    for v in SLOW_STEPS {
                        let text = if v == 0 {
                            "off".to_string()
                        } else {
                            format!("{v}s")
                        };
                        ui.selectable_value(&mut slow, v, text);
                    }
                });
            if slow != room.slow_mode_secs {
                out.push(update(UpdateChatRoomRequest {
                    slow_mode_secs: Some(slow),
                    ..Default::default()
                }));
            }
        });
        ui.horizontal(|ui| {
            ui.label("Delete messages after:");
            let mut days = room.retention_days.unwrap_or(0);
            let label = |d: u32| {
                if d == 0 {
                    "never".to_string()
                } else {
                    format!("{d} days")
                }
            };
            egui::ComboBox::from_id_salt("retention")
                .width(80.0)
                .selected_text(label(days))
                .show_ui(ui, |ui| {
                    for d in RETENTION_STEPS {
                        ui.selectable_value(&mut days, d, label(d));
                    }
                });
            if days != room.retention_days.unwrap_or(0) {
                out.push(update(UpdateChatRoomRequest {
                    retention_days: Some(days),
                    ..Default::default()
                }));
            }
        });
        ui.horizontal(|ui| {
            let archive = if room.archived { "Reopen" } else { "Archive" };
            if ui
                .small_button(archive)
                .on_hover_text("Archived chats are read-only")
                .clicked()
            {
                out.push(update(UpdateChatRoomRequest {
                    archived: Some(!room.archived),
                    ..Default::default()
                }));
            }
            if ui.small_button("Delete all pictures").clicked() {
                self.confirm_clear = Some(true);
            }
            if ui.small_button("Delete all messages").clicked() {
                self.confirm_clear = Some(false);
            }
        });
        if let Some(pictures_only) = self.confirm_clear {
            ui.horizontal(|ui| {
                ui.colored_label(
                    egui::Color32::from_rgb(230, 150, 60),
                    if pictures_only {
                        "Delete every picture in this chat?"
                    } else {
                        "Delete every message in this chat?"
                    },
                );
                if ui.small_button("Yes").clicked() {
                    out.push(Cmd::ChatClear {
                        room: room.id.clone(),
                        pictures_only,
                    });
                    self.confirm_clear = None;
                }
                if ui.small_button("No").clicked() {
                    self.confirm_clear = None;
                }
            });
        }
    }

    /// A picture in the message list: drawn when loaded, asked for otherwise.
    fn picture(&mut self, ui: &mut egui::Ui, s: &Shared, m: &ChatMessage, out: &mut Vec<Cmd>) {
        match s.pictures.get(&m.id) {
            Some(Picture::Ready(img)) => {
                let tex = self.textures.entry(m.id).or_insert_with(|| {
                    ui.ctx().load_texture(
                        format!("picture-{}", m.id),
                        (**img).clone(),
                        egui::TextureOptions::LINEAR,
                    )
                });
                let max = ui.available_width().min(PICTURE_WIDTH as f32);
                ui.add(egui::Image::new(&*tex).max_width(max));
            }
            Some(Picture::Failed(e)) => {
                ui.weak(e);
            }
            None => {
                if self.requested.insert(m.id) {
                    out.push(Cmd::LoadPicture { id: m.id });
                }
                ui.weak("loading picture...");
            }
        }
    }
}

const RETENTION_STEPS: [u32; 6] = [0, 1, 7, 30, 90, 365];

impl Panel {
    /// Draw the panel into `ui`: the channel bar on top (with `top` below it,
    /// where the app puts its voice controls), the chat on the right and the
    /// groups in the middle. People who run the channel get the admin tools;
    /// everyone else sees who is where. `embedded` leaves out what the app
    /// window shows itself.
    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        embedded: bool,
        top: &mut dyn FnMut(&mut egui::Ui),
        group: &mut dyn FnMut(&mut egui::Ui, &fleetcomms_proto::Group),
    ) {
        // Work on a copy so requests can be sent while drawing.
        let snapshot = {
            let s = self.shared.lock().expect("panel state");
            Shared {
                roster: s.roster.clone(),
                users: s.users.clone(),
                templates: s.templates.clone(),
                status: s.status.clone(),
                error: s.error.clone(),
                live: s.live,
                rooms: s.rooms.clone(),
                chat_room: s.chat_room.clone(),
                messages: s.messages.clone(),
                unread: s.unread.clone(),
                pictures: s.pictures.clone(),
            }
        };
        let runs = self.runs(&snapshot);
        egui::Panel::top("top").show(ui, |ui| {
            self.top_bar(ui, &snapshot, runs, embedded);
            top(ui);
        });
        // A picture file dropped on the window goes to the open chat.
        let dropped: Vec<PathBuf> = ui.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .filter(|p| !p.as_os_str().is_empty())
                .collect()
        });
        if !dropped.is_empty() {
            let open = snapshot
                .chat_room
                .as_ref()
                .and_then(|id| snapshot.rooms.iter().find(|r| &r.id == id));
            match open {
                Some(r) if r.access.pictures && !r.archived => {
                    for path in dropped {
                        self.send(Cmd::ChatPicture {
                            room: r.id.clone(),
                            path,
                            caption: String::new(),
                        });
                    }
                }
                _ => {
                    self.shared.lock().expect("panel state").error =
                        Some("You cannot post pictures in the open chat.".into());
                }
            }
        }
        egui::Panel::right("chat")
            .resizable(true)
            .default_size(340.0)
            .min_size(240.0)
            .show(ui, |ui| {
                for c in self.chat_pane(ui, &snapshot) {
                    self.send(c);
                }
            });
        egui::CentralPanel::default().show(ui, |ui| {
            let Some(r) = &snapshot.roster else {
                ui.label("Loading...");
                return;
            };
            let mut cmds = Vec::new();
            egui::ScrollArea::horizontal()
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
                .show(ui, |ui| {
                    ui.horizontal_top(|ui| {
                        // Each column lays out top to bottom inside the row.
                        if runs {
                            cmds.extend(
                                ui.vertical(|ui| self.unassigned_column(ui, &snapshot))
                                    .inner,
                            );
                        }
                        if r.channel.groups.is_empty() {
                            ui.weak(if runs {
                                "No groups yet: add one above."
                            } else {
                                "No groups yet."
                            });
                        }
                        for gi in 0..r.channel.groups.len() {
                            if runs {
                                cmds.extend(
                                    ui.vertical(|ui| {
                                        self.group_column(ui, &snapshot, gi, &mut *group)
                                    })
                                    .inner,
                                );
                            } else {
                                ui.vertical(|ui| self.group_view(ui, &snapshot, gi, &mut *group));
                            }
                        }
                    });
                });
            for c in cmds {
                self.send(c);
            }
        });
    }
}
