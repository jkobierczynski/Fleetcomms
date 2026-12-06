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
    ServerEvent, Template, TemplateGroup, UpdateChatRoomRequest, UpdateGroupRequest, UserInfo,
    UserSummary,
};
use std::collections::{HashMap, HashSet};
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
}

/// What is dragged: a person.
struct Drag {
    user_id: String,
    from_group: Option<String>,
}

pub async fn run(mut api: Api, channel_id: String, channel_name: String) -> Result<()> {
    let me = api
        .user()
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("no user"))?;
    // Fail early (wrong channel, no access) instead of opening an empty window.
    api.roster(&channel_id).await?;

    let shared = Arc::new(Mutex::new(Shared::default()));
    let (tx, rx) = mpsc::unbounded_channel();
    let _ = tx.send(Cmd::Refresh);
    let runtime = tokio::runtime::Handle::current();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(format!("Fleetcomms admin: {channel_name}"))
            .with_inner_size([1450.0, 720.0]),
        ..Default::default()
    };
    let title = format!("Fleetcomms admin: {channel_name}");
    let worker_shared = shared.clone();
    let worker_channel = channel_id.clone();
    // The window blocks this thread until it is closed; the worker runs on the runtime.
    tokio::task::block_in_place(move || {
        eframe::run_native(
            &title,
            options,
            Box::new(move |cc| {
                let ctx = cc.egui_ctx.clone();
                runtime.spawn(worker(api, worker_channel, worker_shared, rx, ctx));
                Ok(Box::new(Panel {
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
                }))
            }),
        )
    })
    .map_err(|e| anyhow::anyhow!("could not open the window: {e}"))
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
                    Ok((url, token)) => events::spawn(&url, &token, up_tx.clone()).await,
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
        _ => {}
    }
    Ok(())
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
        // Chat commands go through run_chat.
        _ => String::new(),
    })
}

// --- window ----------------------------------------------------------------------

struct Panel {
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

    fn top_bar(&mut self, ui: &mut egui::Ui, s: &Shared) {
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

    fn group_column(&mut self, ui: &mut egui::Ui, s: &Shared, gi: usize) -> Option<Cmd> {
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
                    let mut text = m.display_name.clone();
                    if m.is_lead {
                        text = format!("{text}  (lead)");
                    }
                    if m.muted {
                        text = format!("{text}  (muted)");
                    }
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
                                |ui| ui.label(&u.display_name),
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
                    out.push(Cmd::ChatUpdate {
                        room: room.id.clone(),
                        req: UpdateChatRoomRequest {
                            slow_mode_secs: Some(slow),
                            ..Default::default()
                        },
                    });
                }
                let archive = if room.archived { "Reopen" } else { "Archive" };
                if ui
                    .small_button(archive)
                    .on_hover_text("Archived chats are read-only")
                    .clicked()
                {
                    out.push(Cmd::ChatUpdate {
                        room: room.id.clone(),
                        req: UpdateChatRoomRequest {
                            archived: Some(!room.archived),
                            ..Default::default()
                        },
                    });
                }
            });
        }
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
        let input_h = 36.0;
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
                            ui.add(egui::Label::new(&m.body).selectable(false).wrap());
                            if m.pinned {
                                ui.weak("(pinned)");
                            }
                        })
                        .response
                        .interact(egui::Sense::click());
                    if room.access.admin || mine {
                        let resp = resp.on_hover_text("Right-click for pin and delete");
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
                            if ui.button("Delete").clicked() {
                                out.push(Cmd::ChatDelete { id: m.id });
                                ui.close();
                            }
                        });
                    }
                }
            });
        ui.separator();
        ui.horizontal(|ui| {
            let hint = if can_post {
                "Message (Enter sends)"
            } else if room.archived {
                "Archived: read-only"
            } else {
                "You can read but not write here"
            };
            let edit = ui.add_enabled(
                can_post,
                egui::TextEdit::singleline(&mut self.chat_text)
                    .hint_text(hint)
                    .char_limit(fleetcomms_proto::MAX_CHAT_MESSAGE)
                    .desired_width(ui.available_width() - 60.0),
            );
            let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let clicked = ui
                .add_enabled(can_post, egui::Button::new("Send"))
                .clicked();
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

impl eframe::App for Panel {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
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
            }
        };
        egui::Panel::top("top").show(ui, |ui| {
            self.top_bar(ui, &snapshot);
        });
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
                ui.label(format!("Loading {}...", self.channel_id));
                return;
            };
            let mut cmds = Vec::new();
            egui::ScrollArea::horizontal()
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
                .show(ui, |ui| {
                    ui.horizontal_top(|ui| {
                        // Each column lays out top to bottom inside the row.
                        cmds.extend(
                            ui.vertical(|ui| self.unassigned_column(ui, &snapshot))
                                .inner,
                        );
                        for gi in 0..r.channel.groups.len() {
                            cmds.extend(
                                ui.vertical(|ui| self.group_column(ui, &snapshot, gi)).inner,
                            );
                        }
                    });
                });
            for c in cmds {
                self.send(c);
            }
        });
    }
}
