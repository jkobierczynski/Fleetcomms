//! The Fleet command admin panel: a window with one column per group of a
//! channel. Drag people between columns to move them; each person and group
//! has a menu for leads, mutes, kicks, locks and the rest. The panel follows
//! the server's events, so it shows moves made by others within a second.
//!
//! The window runs on the main thread; a tokio task owns the API client and
//! does every request, so the window never waits on the network.

use crate::api::Api;
use crate::events::{self, Update};
use anyhow::Result;
use eframe::egui;
use fleetcomms_proto::{
    AppRole, CreateTemplateRequest, GroupKind, Roster, ServerEvent, Template, TemplateGroup,
    UpdateGroupRequest, UserInfo, UserSummary,
};
use std::collections::HashMap;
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
            .with_inner_size([1150.0, 680.0]),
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
    loop {
        tokio::select! {
            cmd = rx.recv() => {
                let Some(cmd) = cmd else { break };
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
                ui.weak("Only Fleet command and Org admins see the account list.");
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
            }
        };
        egui::Panel::top("top").show(ui, |ui| {
            self.top_bar(ui, &snapshot);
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
