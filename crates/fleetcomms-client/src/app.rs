//! The Fleetcomms app: one window for players and the people who run ops.
//!
//! Sign in, pick a channel on the left, join a group's voice with one click,
//! talk with the button or your push-to-talk buttons, chat on the right, and
//! set everything in Settings. People who run a channel get the admin tools
//! (groups, moves, leads, chat rules) in the same window.
//!
//! The window runs on the main thread. Requests run as tasks on the tokio
//! runtime and voice runs on its own thread, so the window never waits.

use crate::api::Api;
use crate::config::{self, Config, PTT_NETS};
use crate::panel::Panel;
use crate::ptt::Input;
use crate::voice::{self, Host, VoiceState, WindowHost};
use anyhow::Result;
use eframe::egui;
use fleetcomms_proto::{AppRole, Channel, Group, GroupKind, Net, UserInfo};
use std::cell::RefCell;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

const GREEN: egui::Color32 = egui::Color32::from_rgb(110, 210, 130);
const RED: egui::Color32 = egui::Color32::from_rgb(230, 90, 90);
const AMBER: egui::Color32 = egui::Color32::from_rgb(230, 170, 70);

/// How often the channel list is fetched again.
const CHANNELS_EVERY: Duration = Duration::from_secs(20);

pub async fn run() -> Result<()> {
    let runtime = tokio::runtime::Handle::current();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Fleetcomms")
            .with_inner_size([1280.0, 760.0])
            .with_min_inner_size([760.0, 480.0]),
        ..Default::default()
    };
    tokio::task::block_in_place(move || {
        eframe::run_native(
            "Fleetcomms",
            options,
            Box::new(move |cc| Ok(Box::new(App::new(cc.egui_ctx.clone(), runtime)))),
        )
    })
    .map_err(|e| anyhow::anyhow!("could not open the window: {e}"))
}

/// What background tasks hand back to the window.
#[derive(Default)]
struct Shared {
    /// Something is running that the user waits for, e.g. the browser sign-in.
    busy: Option<String>,
    error: Option<String>,
    status: String,
    /// A finished sign-in (or the saved session at start).
    signed_in: Option<(Api, UserInfo)>,
    /// The saved session could not be used: show the sign-in screen.
    need_sign_in: bool,
    channels: Option<Vec<Channel>>,
    /// The last invite code made here.
    invite: Option<String>,
    /// A push-to-talk capture finished: lines to show.
    captured: Option<Vec<String>>,
    capturing: Option<Net>,
    /// Microphone level for the threshold test, decaying peak in dB.
    level: Option<f32>,
    away: Option<bool>,
    signed_out: bool,
    /// The audio device list, once read.
    devices: Option<voice::AudioDevices>,
    /// A newer signed release, and whether it is installed already.
    update: Option<fleetcomms_proto::update::Manifest>,
    updating: bool,
    updated: bool,
}

type SharedRef = Arc<Mutex<Shared>>;

enum Screen {
    Starting,
    SignIn,
    Main,
}

/// A running voice session.
struct VoiceRun {
    channel_id: String,
    tx: mpsc::UnboundedSender<Input>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl VoiceRun {
    fn running(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }
}

/// What the voice card and group buttons ask for while drawing.
enum Action {
    Join {
        channel: String,
        group: Option<String>,
    },
    MoveTo(String),
    Monitor(String, bool),
    Talk(Net, bool),
    Leave,
    ListenOnly(bool),
}

struct App {
    ctx: egui::Context,
    runtime: tokio::runtime::Handle,
    shared: SharedRef,
    screen: Screen,
    // Sign-in form.
    server: String,
    invite_code: String,
    invite_name: String,
    // Signed in.
    api: Option<Api>,
    me: Option<UserInfo>,
    channels: Vec<Channel>,
    channels_at: Option<Instant>,
    selected: Option<String>,
    panel: Option<Panel>,
    voice: Option<VoiceRun>,
    voice_state: Arc<Mutex<VoiceState>>,
    listen_only: bool,
    /// Nets whose talk button is held down.
    talking: Vec<Net>,
    away: bool,
    /// When you last changed away here: the roster catches up a moment later.
    away_set: Option<Instant>,
    // Side tools.
    new_channel: String,
    invite_role: AppRole,
    invite_hours: u32,
    settings_open: bool,
    settings: Option<Config>,
    meter: Option<fleetcomms_input::MicMeter>,
    confirm_sign_out: bool,
    /// What the last push-to-talk capture did.
    capture_note: Option<String>,
    devices: Option<voice::AudioDevices>,
    update_checked: bool,
}

impl App {
    fn new(ctx: egui::Context, runtime: tokio::runtime::Handle) -> Self {
        let saved_server = crate::store::load_session()
            .ok()
            .flatten()
            .map(|s| s.server)
            .or_else(|| std::env::var("FLEETCOMMS_SERVER").ok())
            .unwrap_or_default();
        let app = App {
            ctx,
            runtime,
            shared: Arc::default(),
            screen: Screen::Starting,
            server: saved_server,
            invite_code: String::new(),
            invite_name: String::new(),
            api: None,
            me: None,
            channels: Vec::new(),
            channels_at: None,
            selected: None,
            panel: None,
            voice: None,
            voice_state: Arc::default(),
            listen_only: false,
            talking: Vec::new(),
            away: false,
            away_set: None,
            new_channel: String::new(),
            invite_role: AppRole::Guest,
            invite_hours: 48,
            settings_open: false,
            settings: None,
            meter: None,
            confirm_sign_out: false,
            capture_note: None,
            devices: None,
            update_checked: false,
        };
        // Use the saved session if there is one.
        let shared = app.shared.clone();
        let ctx = app.ctx.clone();
        app.runtime.spawn(async move {
            let got = Api::resume().await;
            let mut s = shared.lock().expect("app state");
            match got {
                Ok(api) => match api.user() {
                    Some(me) => s.signed_in = Some((api, me)),
                    None => s.need_sign_in = true,
                },
                Err(e) => {
                    s.need_sign_in = true;
                    // "Not signed in" is the normal first start, not an error.
                    if crate::store::load_session().ok().flatten().is_some() {
                        s.error = Some(format!("{e:#}"));
                    }
                }
            }
            drop(s);
            ctx.request_repaint();
        });
        app
    }

    /// Run a request in the background. Its line goes to the status bar,
    /// its error to the error bar.
    fn task<F>(&self, f: F)
    where
        F: Future<Output = Result<String>> + Send + 'static,
    {
        let shared = self.shared.clone();
        let ctx = self.ctx.clone();
        self.runtime.spawn(async move {
            let r = f.await;
            {
                let mut s = shared.lock().expect("app state");
                match r {
                    Ok(line) => {
                        s.error = None;
                        if !line.is_empty() {
                            s.status = line;
                        }
                    }
                    Err(e) => s.error = Some(format!("{e:#}")),
                }
            }
            ctx.request_repaint();
        });
    }

    fn refresh_channels(&mut self) {
        let Some(api) = self.api.clone() else { return };
        self.channels_at = Some(Instant::now());
        let shared = self.shared.clone();
        self.task(async move {
            let mut api = api;
            let chans = api.channels().await?;
            shared.lock().expect("app state").channels = Some(chans);
            Ok(String::new())
        });
    }

    fn select(&mut self, channel_id: &str) {
        if self.selected.as_deref() == Some(channel_id) {
            return;
        }
        let (Some(api), Some(me)) = (self.api.clone(), self.me.clone()) else {
            return;
        };
        self.selected = Some(channel_id.to_string());
        self.panel = Some(Panel::new(
            api,
            me,
            channel_id.to_string(),
            self.ctx.clone(),
            &self.runtime,
        ));
    }

    fn voice_here(&self, channel_id: &str) -> bool {
        self.voice
            .as_ref()
            .is_some_and(|v| v.running() && v.channel_id == channel_id)
    }

    /// Join a channel's voice (in `group`, or the group you are in), leaving
    /// any other channel first.
    fn join(&mut self, channel_id: String, group: Option<String>) {
        if self.voice_here(&channel_id) {
            if let (Some(g), Some(v)) = (group, &self.voice) {
                let _ = v.tx.send(Input::MoveTo(g));
            }
            return;
        }
        let Some(api) = self.api.clone() else { return };
        let Some(channel) = self.channels.iter().find(|c| c.id == channel_id).cloned() else {
            return;
        };
        let previous = self.voice.take().and_then(|mut v| {
            let _ = v.tx.send(Input::Quit);
            v.thread.take()
        });
        self.talking.clear();
        let overlay = Config::load()
            .and_then(|c| c.overlay.options())
            .unwrap_or_else(|e| {
                self.shared.lock().expect("app state").error = Some(format!("overlay: {e:#}"));
                None
            });
        let (tx, rx) = mpsc::unbounded_channel();
        let ctx = self.ctx.clone();
        let host = Host::Window(WindowHost {
            inputs: rx,
            input_tx: tx.clone(),
            state: self.voice_state.clone(),
            repaint: Arc::new(move || ctx.request_repaint()),
        });
        let opts = voice::JoinOptions {
            channel_id: channel.id.clone(),
            channel_name: channel.name.clone(),
            join_group: group,
            monitor: Vec::new(),
            listen_only: self.listen_only,
            ptt_key: None,
            overlay,
        };
        let runtime = self.runtime.clone();
        let shared = self.shared.clone();
        let ctx = self.ctx.clone();
        // Voice gets its own thread: audio and the overlay need not be Send.
        let thread = std::thread::Builder::new()
            .name("voice".into())
            .spawn(move || {
                if let Some(t) = previous {
                    let _ = t.join(); // Let the old session close its rooms first.
                }
                let mut api = api;
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    runtime.block_on(voice::join(&mut api, opts, host))
                }));
                let err = match r {
                    Ok(Ok(())) => None,
                    Ok(Err(e)) => Some(format!("Voice: {e:#}")),
                    Err(_) => Some("Voice stopped unexpectedly. Join again.".to_string()),
                };
                if err.is_some() {
                    shared.lock().expect("app state").error = err;
                }
                ctx.request_repaint();
            });
        match thread {
            Ok(t) => {
                self.voice = Some(VoiceRun {
                    channel_id: channel.id,
                    tx,
                    thread: Some(t),
                })
            }
            Err(e) => {
                self.shared.lock().expect("app state").error = Some(format!("Voice: {e}"));
            }
        }
    }

    fn leave(&mut self) {
        if let Some(v) = &self.voice {
            let _ = v.tx.send(Input::Quit);
        }
        self.talking.clear();
    }

    fn apply(&mut self, a: Action) {
        let send = |app: &App, input: Input| {
            if let Some(v) = &app.voice {
                let _ = v.tx.send(input);
            }
        };
        match a {
            Action::Join { channel, group } => self.join(channel, group),
            Action::MoveTo(g) => send(self, Input::MoveTo(g)),
            Action::Monitor(g, on) => {
                let mut m = self
                    .voice_state
                    .lock()
                    .expect("voice state")
                    .monitoring
                    .clone();
                m.retain(|x| *x != g);
                if on {
                    m.push(g);
                }
                send(self, Input::Monitor(m));
            }
            Action::Talk(net, on) => {
                if on && !self.talking.contains(&net) {
                    self.talking.push(net);
                    send(self, Input::TalkStart(net));
                } else if !on && self.talking.contains(&net) {
                    self.talking.retain(|n| *n != net);
                    send(self, Input::TalkStop(net));
                }
            }
            Action::Leave => self.leave(),
            Action::ListenOnly(v) => self.listen_only = v,
        }
    }

    fn set_away(&mut self, away: bool) {
        self.away = away;
        self.away_set = Some(Instant::now());
        let in_voice = self.voice.as_ref().is_some_and(VoiceRun::running);
        if in_voice {
            // The session tells the server and stops voice activation meanwhile.
            if let Some(v) = &self.voice {
                let _ = v.tx.send(Input::ToggleAway);
            }
            return;
        }
        let Some(api) = self.api.clone() else { return };
        self.task(async move {
            let mut api = api;
            api.set_away(away).await?;
            Ok(if away {
                "You are away."
            } else {
                "You are back."
            }
            .into())
        });
    }

    fn sign_out(&mut self) {
        self.leave();
        self.panel = None;
        self.selected = None;
        let Some(api) = self.api.take() else { return };
        self.me = None;
        self.channels.clear();
        self.screen = Screen::SignIn;
        let shared = self.shared.clone();
        self.task(async move {
            let mut api = api;
            let r = api.logout().await;
            shared.lock().expect("app state").signed_out = true;
            r.map(|_| "Signed out.".into())
        });
    }

    // --- screens -----------------------------------------------------------------

    fn sign_in_screen(&mut self, ui: &mut egui::Ui, busy: Option<&str>, error: Option<&str>) {
        egui::CentralPanel::default().show(ui, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(60.0);
                ui.label(egui::RichText::new("Fleetcomms").size(34.0).strong());
                ui.label("Fleet voice and chat for your org.");
                ui.add_space(24.0);
            });
            ui.horizontal(|ui| {
                ui.add_space((ui.available_width() - 420.0).max(0.0) / 2.0);
                ui.vertical(|ui| {
                    ui.set_width(420.0);
                    ui.label("Your org's server");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.server)
                            .hint_text("https://comms.example.org")
                            .desired_width(420.0),
                    );
                    ui.add_space(12.0);
                    let ready = !self.server.trim().is_empty() && busy.is_none();
                    if ui
                        .add_enabled(
                            ready,
                            egui::Button::new("Sign in with Discord")
                                .min_size([420.0, 32.0].into()),
                        )
                        .clicked()
                    {
                        self.start_discord();
                    }
                    ui.add_space(18.0);
                    ui.separator();
                    ui.label("Or, with an invite code from your org:");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.invite_code)
                            .hint_text("ABCD-EFGH-JKLM-NPQR")
                            .desired_width(420.0),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut self.invite_name)
                            .hint_text("The name others will see")
                            .desired_width(420.0),
                    );
                    let ready = ready
                        && !self.invite_code.trim().is_empty()
                        && !self.invite_name.trim().is_empty();
                    if ui
                        .add_enabled(ready, egui::Button::new("Use invite code"))
                        .clicked()
                    {
                        self.start_invite();
                    }
                    ui.add_space(12.0);
                    if let Some(b) = busy {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(b);
                        });
                    }
                    if let Some(e) = error {
                        ui.colored_label(RED, e);
                    }
                });
            });
        });
    }

    fn start_discord(&mut self) {
        let server = self.server.trim().to_string();
        let shared = self.shared.clone();
        let ctx = self.ctx.clone();
        {
            let mut s = shared.lock().expect("app state");
            s.busy = Some(
                "Your browser opened: sign in with Discord there, then come back here.".into(),
            );
            s.error = None;
        }
        self.runtime.spawn(async move {
            let r = crate::login::discord(&server).await;
            finish_sign_in(&shared, r).await;
            ctx.request_repaint();
        });
    }

    fn start_invite(&mut self) {
        let server = self.server.trim().to_string();
        let code = self.invite_code.trim().to_string();
        let name = self.invite_name.trim().to_string();
        let shared = self.shared.clone();
        let ctx = self.ctx.clone();
        {
            let mut s = shared.lock().expect("app state");
            s.busy = Some("Signing in...".into());
            s.error = None;
        }
        self.runtime.spawn(async move {
            let r = crate::login::invite(&server, &code, &name).await;
            finish_sign_in(&shared, r).await;
            ctx.request_repaint();
        });
    }

    fn top_bar(&mut self, ui: &mut egui::Ui, status: &str, error: Option<&str>) {
        let Some(me) = self.me.clone() else { return };
        egui::Panel::top("app_top").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.heading("Fleetcomms");
                ui.separator();
                ui.label(format!("{} ({})", me.display_name, role_name(me.role)));
                let mut away = self.away;
                if ui
                    .checkbox(&mut away, "I'm away")
                    .on_hover_text("Others see \"away\" next to your name; voice activation pauses")
                    .changed()
                {
                    self.set_away(away);
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    self.update_button(ui);
                    if ui.button("Settings").clicked() {
                        self.settings_open = !self.settings_open;
                        if self.settings_open {
                            self.settings = Config::load().ok();
                            self.load_devices();
                        }
                    }
                    if self.confirm_sign_out {
                        if ui.button("No").clicked() {
                            self.confirm_sign_out = false;
                        }
                        if ui.button("Yes, sign out").clicked() {
                            self.confirm_sign_out = false;
                            self.sign_out();
                        }
                    } else if ui.button("Sign out").clicked() {
                        self.confirm_sign_out = true;
                    }
                });
            });
            match error {
                Some(e) => {
                    ui.colored_label(RED, e);
                }
                None if !status.is_empty() => {
                    ui.label(status);
                }
                None => {}
            }
        });
    }

    /// "Update to x.y.z" when a newer signed release is out; "Restart" once it
    /// is installed.
    fn update_button(&mut self, ui: &mut egui::Ui) {
        let (offer, updating, updated) = {
            let s = self.shared.lock().expect("app state");
            (s.update.clone(), s.updating, s.updated)
        };
        if updated {
            if ui
                .button(egui::RichText::new("Restart to finish the update").color(GREEN))
                .clicked()
            {
                match crate::update::restart() {
                    Ok(()) => ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close),
                    Err(e) => {
                        self.shared.lock().expect("app state").error =
                            Some(format!("restart: {e:#}"))
                    }
                }
            }
        } else if updating {
            ui.spinner();
            ui.label("Updating...");
        } else if let Some(m) = offer
            && ui
                .button(egui::RichText::new(format!("Update to {}", m.version)).color(GREEN))
                .on_hover_text(format!(
                    "You have {}. The download is checked against Fleetcomms' release \
                     signature before it replaces anything.",
                    crate::update::CURRENT
                ))
                .clicked()
        {
            let shared = self.shared.clone();
            let ctx = self.ctx.clone();
            shared.lock().expect("app state").updating = true;
            self.runtime.spawn(async move {
                let r = crate::update::install(&m).await;
                {
                    let mut s = shared.lock().expect("app state");
                    s.updating = false;
                    match r {
                        Ok(()) => s.updated = true,
                        Err(e) => s.error = Some(format!("Update: {e:#}")),
                    }
                }
                ctx.request_repaint();
            });
        }
    }

    /// Look for a newer release once per start, quietly.
    fn check_update(&mut self) {
        if self.update_checked || crate::update::PUBLIC_KEY.is_none() {
            return;
        }
        self.update_checked = true;
        let shared = self.shared.clone();
        let ctx = self.ctx.clone();
        self.runtime.spawn(async move {
            match crate::update::check().await {
                Ok(m) => shared.lock().expect("app state").update = m,
                Err(e) => tracing::debug!(error = %e, "update check"),
            }
            ctx.request_repaint();
        });
    }

    fn channel_list(&mut self, ui: &mut egui::Ui, invite: Option<&str>) {
        let Some(me) = self.me.clone() else { return };
        egui::Panel::left("channels")
            .resizable(true)
            .default_size(220.0)
            .min_size(180.0)
            .show(ui, |ui| {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.heading("Channels");
                    if ui.small_button("Refresh").clicked() {
                        self.refresh_channels();
                    }
                });
                ui.separator();
                if self.channels.is_empty() {
                    ui.weak(if me.role.can_manage_channels() {
                        "No channels yet. Make one below."
                    } else {
                        "No channels yet. Your org's admins make them."
                    });
                }
                let mut pick = None;
                for c in &self.channels {
                    let here = self.voice_here(&c.id);
                    let label = if here {
                        format!("{}  (in voice)", c.name)
                    } else {
                        c.name.clone()
                    };
                    let text = if here {
                        egui::RichText::new(label).color(GREEN)
                    } else {
                        egui::RichText::new(label)
                    };
                    let groups: Vec<&str> = c.groups.iter().map(|g| g.name.as_str()).collect();
                    if ui
                        .selectable_label(self.selected.as_deref() == Some(c.id.as_str()), text)
                        .on_hover_text(if groups.is_empty() {
                            "No groups yet".to_string()
                        } else {
                            format!("Groups: {}", groups.join(", "))
                        })
                        .clicked()
                    {
                        pick = Some(c.id.clone());
                    }
                }
                if let Some(id) = pick {
                    self.select(&id);
                }
                if me.role.can_manage_channels() {
                    ui.add_space(12.0);
                    ui.separator();
                    ui.label("New channel (one op):");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.new_channel)
                            .hint_text("Op Night")
                            .desired_width(f32::INFINITY),
                    );
                    if ui.button("Create").clicked() && !self.new_channel.trim().is_empty() {
                        self.create_channel();
                    }
                }
                if me.role >= AppRole::FleetCommand {
                    ui.add_space(12.0);
                    ui.separator();
                    ui.label("Invite someone without Discord:");
                    ui.horizontal(|ui| {
                        egui::ComboBox::from_id_salt("invite_role")
                            .selected_text(role_name(self.invite_role))
                            .show_ui(ui, |ui| {
                                for r in [AppRole::Guest, AppRole::Member] {
                                    ui.selectable_value(&mut self.invite_role, r, role_name(r));
                                }
                            });
                        ui.add(
                            egui::DragValue::new(&mut self.invite_hours)
                                .range(1..=720)
                                .suffix(" h"),
                        );
                    });
                    if ui.button("Make invite code").clicked() {
                        let Some(api) = self.api.clone() else { return };
                        let (role, hours) = (self.invite_role, self.invite_hours);
                        let shared = self.shared.clone();
                        self.task(async move {
                            let mut api = api;
                            let inv = api.create_invite(role, hours).await?;
                            shared.lock().expect("app state").invite = Some(inv.code);
                            Ok(format!("Invite made: valid {hours} h, single use."))
                        });
                    }
                    if let Some(code) = invite {
                        ui.horizontal(|ui| {
                            ui.monospace(code);
                            if ui.small_button("Copy").clicked() {
                                ui.ctx().copy_text(code.to_string());
                            }
                        });
                    }
                }
            });
    }

    fn create_channel(&mut self) {
        let Some(api) = self.api.clone() else { return };
        let name = self.new_channel.trim().to_string();
        self.new_channel.clear();
        let shared = self.shared.clone();
        self.task(async move {
            let mut api = api;
            let ch = api.create_channel(&name).await?;
            // A new op starts with a command net and one group to rename.
            let _ = api
                .create_group(&ch.id, "Command", false, GroupKind::Command)
                .await;
            let _ = api
                .create_group(&ch.id, "Group 1", false, GroupKind::Squad)
                .await;
            let chans = api.channels().await?;
            shared.lock().expect("app state").channels = Some(chans);
            Ok(format!(
                "Made {}, with a command net and Group 1. Rename or add groups in the channel.",
                ch.name
            ))
        });
    }

    /// The voice controls above the groups.
    fn voice_card(
        &self,
        ui: &mut egui::Ui,
        channel_id: &str,
        vs: &VoiceState,
        my_group: Option<&str>,
        actions: &RefCell<Vec<Action>>,
    ) {
        let act = |a: Action| actions.borrow_mut().push(a);
        ui.add_space(4.0);
        egui::Frame::group(ui.style())
            .inner_margin(8.0)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                let here = self.voice_here(channel_id) && vs.channel_id == channel_id;
                if !here {
                    ui.horizontal(|ui| {
                        ui.strong("Voice");
                        if self.voice.as_ref().is_some_and(VoiceRun::running) {
                            ui.label(
                                "You are in voice in another channel; joining here leaves it.",
                            );
                        } else {
                            ui.label("You are not in voice here.");
                        }
                    });
                    ui.horizontal(|ui| {
                        match my_group {
                            Some(_) => {
                                if ui
                                    .button("Join voice in my group")
                                    .on_hover_text("Or press Join on another group below")
                                    .clicked()
                                {
                                    act(Action::Join {
                                        channel: channel_id.to_string(),
                                        group: None,
                                    });
                                }
                            }
                            None => {
                                ui.label("Press Join on a group below to talk with it.");
                            }
                        }
                        let mut lo = self.listen_only;
                        if ui
                            .checkbox(&mut lo, "listen only")
                            .on_hover_text("Hear everyone, never transmit")
                            .changed()
                        {
                            act(Action::ListenOnly(lo));
                        }
                    });
                    return;
                }
                ui.horizontal(|ui| {
                    ui.strong("Voice");
                    if !vs.connected {
                        ui.spinner();
                        ui.label("connecting...");
                    }
                    if ui.button("Leave voice").clicked() {
                        act(Action::Leave);
                    }
                    if vs.away {
                        ui.colored_label(AMBER, "You are away");
                    }
                });
                // Who is on each net, speakers in green.
                for n in &vs.nets {
                    ui.horizontal_wrapped(|ui| {
                        let what = match n.net {
                            Net::Primary => format!("{} (your group)", n.name),
                            Net::Command => format!("{} (command net)", n.name),
                            Net::Broadcast => "Everyone (broadcast)".to_string(),
                            Net::Monitor => format!("{} (listening in)", n.name),
                        };
                        ui.label(egui::RichText::new(what).strong());
                        if !n.talk {
                            ui.weak("listen only");
                        }
                        ui.label(":");
                        let me_tx = vs.transmitting.contains(&n.net)
                            || (n.net == Net::Primary && vs.vad_talking);
                        if n.talk && n.net != Net::Monitor {
                            let you = egui::RichText::new("You");
                            ui.label(if me_tx {
                                you.color(GREEN).strong()
                            } else {
                                you
                            });
                        }
                        if n.people.is_empty() && n.net == Net::Primary {
                            ui.weak("nobody else yet");
                        }
                        for p in &n.people {
                            let mut t = egui::RichText::new(&p.name);
                            if p.speaking {
                                t = t.color(GREEN).strong();
                            } else if p.away {
                                t = t.weak();
                            }
                            ui.label(t).on_hover_text(if p.away { "away" } else { "" });
                        }
                    });
                }
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let nets: Vec<(Net, &str)> = [
                        (Net::Primary, "Hold to talk"),
                        (Net::Command, "Hold: command net"),
                        (Net::Broadcast, "Hold: everyone"),
                    ]
                    .into_iter()
                    .filter(|(net, _)| vs.nets.iter().any(|n| n.net == *net && n.talk))
                    .collect();
                    for (net, label) in nets {
                        let on = vs.transmitting.contains(&net);
                        let mut b = egui::Button::new(label).min_size([130.0, 34.0].into());
                        if on {
                            b = b.fill(egui::Color32::from_rgb(40, 110, 60));
                        }
                        let r = ui.add(b).on_hover_text(
                            "Hold the mouse button down while you speak. Your push-to-talk \
                             buttons from Settings also work while the game has focus.",
                        );
                        let down = r.is_pointer_button_down_on();
                        if down != self.talking.contains(&net) {
                            act(Action::Talk(net, down));
                        }
                    }
                    let keys: Vec<String> = vs
                        .ptt
                        .iter()
                        .map(|(n, k)| match n {
                            Net::Primary => k.clone(),
                            other => format!("{k} ({other})"),
                        })
                        .collect();
                    if keys.is_empty() {
                        ui.colored_label(
                            AMBER,
                            "No push-to-talk button yet: set one in Settings to talk in game.",
                        );
                    } else {
                        ui.label(format!("In game: {}", keys.join(", ")));
                    }
                });
                if vs.vad_allowed {
                    ui.label(match (vs.vad_on, vs.vad_talking) {
                        (true, true) => "Voice activation: hearing you",
                        (true, false) => "Voice activation on",
                        (false, _) => {
                            "This channel allows voice activation (switch it on in Settings)."
                        }
                    });
                }
                egui::CollapsingHeader::new("What happened")
                    .id_salt("voice_log")
                    .show(ui, |ui| {
                        egui::ScrollArea::vertical()
                            .max_height(120.0)
                            .stick_to_bottom(true)
                            .show(ui, |ui| {
                                for l in &vs.log {
                                    ui.weak(l);
                                }
                            });
                    });
            });
    }

    /// Join, move and listen-in buttons under a group's name.
    fn group_buttons(
        &self,
        ui: &mut egui::Ui,
        channel_id: &str,
        vs: &VoiceState,
        g: &Group,
        actions: &RefCell<Vec<Action>>,
    ) {
        let here = self.voice_here(channel_id) && vs.channel_id == channel_id;
        // Command nets are for leads and the people who run the op; the
        // server puts them there on their own.
        let lead_or_up = self
            .me
            .as_ref()
            .is_some_and(|m| m.role >= AppRole::FleetCommand);
        if g.kind == GroupKind::Command && !lead_or_up {
            return;
        }
        // Locked groups only take the people Fleet command puts there.
        let can_enter = !g.locked || lead_or_up;
        ui.horizontal(|ui| {
            if here && vs.group_id.as_deref() == Some(g.id.as_str()) {
                ui.colored_label(GREEN, "You are here");
                return;
            }
            let (label, action) = if here {
                ("Move here", Action::MoveTo(g.id.clone()))
            } else {
                (
                    "Join",
                    Action::Join {
                        channel: channel_id.to_string(),
                        group: Some(g.id.clone()),
                    },
                )
            };
            if can_enter
                && ui
                    .button(label)
                    .on_hover_text("Talk and listen with this group")
                    .clicked()
            {
                actions.borrow_mut().push(action);
            }
            if here && g.monitor_allowed {
                let mut on = vs.monitoring.contains(&g.id);
                if ui
                    .checkbox(&mut on, "listen in")
                    .on_hover_text("Hear this group too, without talking to it")
                    .changed()
                {
                    actions.borrow_mut().push(Action::Monitor(g.id.clone(), on));
                }
            }
        });
    }
}

async fn finish_sign_in(shared: &SharedRef, r: Result<UserInfo>) {
    let api = match r {
        Ok(_) => Api::resume().await,
        Err(e) => Err(e),
    };
    let mut s = shared.lock().expect("app state");
    s.busy = None;
    match api {
        Ok(api) => match api.user() {
            Some(me) => {
                s.error = None;
                s.signed_in = Some((api, me));
            }
            None => s.error = Some("signed in, but no user came back".into()),
        },
        Err(e) => s.error = Some(format!("{e:#}")),
    }
}

fn role_name(r: AppRole) -> &'static str {
    match r {
        AppRole::OrgAdmin => "Org admin",
        AppRole::FleetCommand => "Fleet command",
        AppRole::GroupLead => "Group lead",
        AppRole::Member => "Member",
        AppRole::Guest => "Guest",
    }
}

fn net_name(n: Net) -> &'static str {
    match n {
        Net::Primary => "Your group",
        Net::Command => "Command net",
        Net::Broadcast => "Everyone (broadcast)",
        Net::Monitor => "Monitor",
    }
}

/// A device picker: "Windows default" or one of the listed devices. A saved
/// device that is unplugged stays chosen and says so.
fn device_combo(
    ui: &mut egui::Ui,
    id: &str,
    list: &[config::AudioDevice],
    chosen: &mut Option<config::AudioDevice>,
) -> bool {
    let shown = match chosen {
        None => "Windows default".to_string(),
        Some(d) if voice::find_device(list, d).is_some() => d.name.clone(),
        Some(d) => format!("{} (not plugged in)", d.name),
    };
    let mut pick = chosen.clone();
    egui::ComboBox::from_id_salt(id)
        .width(300.0)
        .selected_text(shown)
        .show_ui(ui, |ui| {
            ui.selectable_value(&mut pick, None, "Windows default");
            for d in list {
                ui.selectable_value(&mut pick, Some(d.clone()), &d.name);
            }
        });
    if pick != *chosen {
        *chosen = pick;
        true
    } else {
        false
    }
}

const CORNERS: [&str; 4] = ["top-left", "top-right", "bottom-left", "bottom-right"];

impl App {
    fn settings_window(
        &mut self,
        ctx: &egui::Context,
        capturing: Option<Net>,
        level: Option<f32>,
        error: Option<&str>,
    ) {
        let note = self.capture_note.clone();
        let mut open = self.settings_open;
        let mut changed = false;
        let mut capture: Option<(Net, bool)> = None;
        let mut clear: Option<Net> = None;
        let mut test = None;
        let mut preview = false;
        let mut devices_changed = false;
        let mut reload_devices = false;
        let devices = self.devices.clone();
        let Some(cfg) = self.settings.as_mut() else {
            self.settings = Config::load().ok();
            return;
        };
        let right = ctx.content_rect().right();
        egui::Window::new("Settings")
            .open(&mut open)
            .default_pos([right - 500.0, 44.0])
            .default_width(460.0)
            .default_height(640.0)
            .collapsible(false)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.heading("Microphone and headphones");
                    match &devices {
                        None => {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label("Looking for devices...");
                            });
                        }
                        Some(list) => {
                            egui::Grid::new("devices").num_columns(2).show(ui, |ui| {
                                ui.label("Microphone");
                                devices_changed |=
                                    device_combo(ui, "mic", &list.microphones, &mut cfg.audio.microphone);
                                ui.end_row();
                                ui.label("Headphones");
                                devices_changed |= device_combo(
                                    ui,
                                    "headphones",
                                    &list.headphones,
                                    &mut cfg.audio.headphones,
                                );
                                ui.end_row();
                            });
                            if ui
                                .small_button("Look again")
                                .on_hover_text("After plugging a headset in or out")
                                .clicked()
                            {
                                reload_devices = true;
                            }
                        }
                    }
                    ui.weak("In voice, a change switches at once.");

                    ui.add_space(10.0);
                    ui.heading("Push-to-talk");
                    ui.label(
                        "Any key, mouse button (middle, 4, 5) or joystick, throttle or pedal \
                         button. These work while the game has focus.",
                    );
                    egui::Grid::new("ptt").num_columns(3).show(ui, |ui| {
                        for net in PTT_NETS {
                            ui.label(net_name(net));
                            let keys: Vec<String> = cfg
                                .bindings_for(net)
                                .unwrap_or_default()
                                .iter()
                                .map(|b| b.describe())
                                .collect();
                            if capturing == Some(net) {
                                ui.colored_label(AMBER, "Press it now... (Esc cancels)");
                            } else if keys.is_empty() {
                                ui.weak("not set");
                            } else {
                                ui.label(keys.join(" or "));
                            }
                            ui.horizontal(|ui| {
                                let free = capturing.is_none();
                                if ui.add_enabled(free, egui::Button::new("Set...")).clicked() {
                                    capture = Some((net, false));
                                }
                                if !keys.is_empty() {
                                    if ui
                                        .add_enabled(free, egui::Button::new("Add..."))
                                        .on_hover_text("Keep the current button and add another")
                                        .clicked()
                                    {
                                        capture = Some((net, true));
                                    }
                                    if ui.add_enabled(free, egui::Button::new("Clear")).clicked() {
                                        clear = Some(net);
                                    }
                                }
                            });
                            ui.end_row();
                        }
                    });
                    if let Some(n) = &note {
                        ui.label(n);
                    }
                    if let Some(e) = error {
                        ui.colored_label(RED, e);
                    }
                    ui.weak("Command net and Everyone only matter for leads and the people who run an op.");

                    ui.add_space(10.0);
                    ui.heading("Voice activation");
                    changed |= ui
                        .checkbox(
                            &mut cfg.voice.activation,
                            "Talk to my group by speaking, where the channel allows it",
                        )
                        .changed();
                    ui.horizontal(|ui| {
                        ui.label("Opens above");
                        changed |= ui
                            .add(
                                egui::Slider::new(&mut cfg.voice.threshold_db, -90.0..=0.0)
                                    .suffix(" dB")
                                    .step_by(1.0),
                            )
                            .changed();
                    });
                    let testing = level.is_some();
                    if ui
                        .button(if testing { "Stop the test" } else { "Test my microphone" })
                        .clicked()
                    {
                        test = Some(!testing);
                    }
                    if let Some(db) = level {
                        let frac = |d: f32| ((d + 70.0) / 70.0).clamp(0.0, 1.0);
                        let (rect, _) = ui.allocate_exact_size(
                            egui::vec2(ui.available_width().min(380.0), 18.0),
                            egui::Sense::hover(),
                        );
                        let p = ui.painter();
                        p.rect_filled(rect, 3.0, egui::Color32::from_gray(40));
                        let mut bar = rect;
                        bar.set_width(rect.width() * frac(db));
                        let on = db >= cfg.voice.threshold_db;
                        p.rect_filled(bar, 3.0, if on { GREEN } else { egui::Color32::GRAY });
                        let x = rect.left() + rect.width() * frac(cfg.voice.threshold_db);
                        p.line_segment(
                            [egui::pos2(x, rect.top()), egui::pos2(x, rect.bottom())],
                            egui::Stroke::new(2.0, AMBER),
                        );
                        ui.label(format!(
                            "{db:.0} dB {}. Speak, then stay quiet: put the line between the two.",
                            if on { "(would talk)" } else { "" }
                        ));
                    }

                    ui.add_space(10.0);
                    ui.heading("In-game overlay");
                    let o = &mut cfg.overlay;
                    changed |= ui.checkbox(&mut o.enabled, "Show who is talking over the game").changed();
                    ui.horizontal(|ui| {
                        ui.label("Corner");
                        let mut corner = o.corner.clone();
                        egui::ComboBox::from_id_salt("corner")
                            .selected_text(if o.x.is_some() { "custom position".into() } else { corner.clone() })
                            .show_ui(ui, |ui| {
                                for c in CORNERS {
                                    ui.selectable_value(&mut corner, c.to_string(), c);
                                }
                            });
                        if corner != o.corner {
                            o.corner = corner;
                            o.x = None;
                            o.y = None;
                            changed = true;
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label("Opacity");
                        changed |= ui
                            .add(egui::Slider::new(&mut o.opacity, 0.2..=1.0))
                            .changed();
                    });
                    changed |= ui
                        .checkbox(&mut o.hide_from_capture, "Keep it out of screenshots and streams")
                        .changed();
                    if ui
                        .button("Preview for 8 seconds")
                        .on_hover_text("Run it with the game open to check the place")
                        .clicked()
                    {
                        preview = true;
                    }

                    ui.add_space(10.0);
                    ui.heading("Chat");
                    if let Ok(Some(h)) = cfg.chat.hotkey() {
                        ui.label(format!("In game, {} opens the chat box (Enter sends, Esc cancels).", h.describe()));
                    }
                    changed |= ui
                        .checkbox(&mut cfg.chat.speak, "Read incoming chat aloud")
                        .changed();
                    ui.horizontal(|ui| {
                        ui.label("Chat lines stay on the overlay");
                        let r = config::OVERLAY_SECS;
                        changed |= ui
                            .add(
                                egui::DragValue::new(&mut cfg.chat.overlay_secs)
                                    .range(*r.start()..=*r.end())
                                    .suffix(" s"),
                            )
                            .changed();
                    });

                    ui.add_space(10.0);
                    ui.weak("Saved at once. Voice settings apply the next time you join voice.");
                });
            });
        self.settings_open = open;
        if devices_changed {
            changed = true;
            // Tell a running session after the save below.
        }
        if changed {
            let r = cfg.overlay.validated().and_then(|_| cfg.save());
            if let Err(e) = r {
                self.shared.lock().expect("app state").error = Some(format!("{e:#}"));
            }
        }
        if let Some(net) = clear {
            cfg.set_bindings_for(net, &[]);
            if let Err(e) = cfg.save() {
                self.shared.lock().expect("app state").error = Some(format!("{e:#}"));
            }
        }
        let preview = preview.then(|| cfg.overlay.validated());
        if let Some((net, add)) = capture {
            self.capture(net, add);
        }
        if let Some(opts) = preview {
            match opts {
                Ok(opts) => {
                    let runtime = self.runtime.clone();
                    std::thread::spawn(move || {
                        let _ = runtime.block_on(crate::preview(opts));
                    });
                }
                Err(e) => self.shared.lock().expect("app state").error = Some(format!("{e:#}")),
            }
        }
        if devices_changed && let Some(v) = &self.voice {
            let _ = v.tx.send(Input::AudioDevices);
        }
        if devices_changed && self.meter.is_some() {
            // The test follows the newly chosen microphone.
            self.stop_meter();
            self.start_meter();
        }
        if reload_devices {
            self.load_devices();
        }
        match test {
            Some(true) => self.start_meter(),
            Some(false) => self.stop_meter(),
            None => {}
        }
        if !self.settings_open {
            self.stop_meter();
        }
    }

    fn capture(&mut self, net: Net, add: bool) {
        let shared = self.shared.clone();
        let ctx = self.ctx.clone();
        shared.lock().expect("app state").capturing = Some(net);
        self.runtime.spawn(async move {
            let got =
                tokio::task::spawn_blocking(|| fleetcomms_input::capture(Duration::from_secs(30)))
                    .await;
            let lines = match got {
                Ok(Ok(fleetcomms_input::Captured::Pressed(b))) => Config::load()
                    .and_then(|mut c| crate::save_binding(&mut c, net, b, add))
                    .unwrap_or_else(|e| vec![format!("Not saved: {e:#}")]),
                Ok(Ok(fleetcomms_input::Captured::Cancelled)) => vec!["Cancelled.".into()],
                Ok(Err(e)) => vec![format!("{e:#}")],
                Err(e) => vec![format!("{e}")],
            };
            {
                let mut s = shared.lock().expect("app state");
                s.capturing = None;
                s.captured = Some(lines);
            }
            ctx.request_repaint();
        });
    }

    /// Read the audio device list in the background.
    fn load_devices(&mut self) {
        self.devices = None;
        let shared = self.shared.clone();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let got = voice::audio_devices().unwrap_or_else(|e| {
                shared.lock().expect("app state").error = Some(format!("{e:#}"));
                voice::AudioDevices::default()
            });
            shared.lock().expect("app state").devices = Some(got);
            ctx.request_repaint();
        });
    }

    fn start_meter(&mut self) {
        let mic = self
            .settings
            .as_ref()
            .and_then(|c| c.audio.microphone.as_ref())
            .map(|d| d.name.clone());
        let shared = self.shared.clone();
        let ctx = self.ctx.clone();
        shared.lock().expect("app state").level = Some(fleetcomms_input::FLOOR_DB);
        let mut last = Instant::now();
        match fleetcomms_input::mic_levels(mic.as_deref(), move |db| {
            let mut s = shared.lock().expect("app state");
            // A peak that falls back slowly is easier to read.
            let shown = s.level.unwrap_or(fleetcomms_input::FLOOR_DB);
            let decayed = shown - last.elapsed().as_secs_f32() * 40.0;
            last = Instant::now();
            s.level = Some(db.max(decayed));
            drop(s);
            ctx.request_repaint();
        }) {
            Ok(m) => self.meter = Some(m),
            Err(e) => {
                let mut s = self.shared.lock().expect("app state");
                s.level = None;
                s.error = Some(format!("microphone: {e:#}"));
            }
        }
    }

    fn stop_meter(&mut self) {
        if self.meter.take().is_some() {
            self.shared.lock().expect("app state").level = None;
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        // Take what the background tasks delivered.
        let (busy, error, status, invite, capturing, level) = {
            let mut s = self.shared.lock().expect("app state");
            if let Some((api, me)) = s.signed_in.take() {
                self.api = Some(api);
                self.me = Some(me);
                self.screen = Screen::Main;
                self.channels_at = None;
            }
            if std::mem::take(&mut s.need_sign_in) {
                self.screen = Screen::SignIn;
            }
            if let Some(c) = s.channels.take() {
                self.channels = c;
            }
            if let Some(a) = s.away.take() {
                self.away = a;
            }
            if let Some(d) = s.devices.take() {
                self.devices = Some(d);
            }
            if let Some(lines) = s.captured.take() {
                self.capture_note = Some(lines.join(" "));
                self.settings = Config::load().ok();
            }
            s.signed_out = false;
            (
                s.busy.clone(),
                s.error.clone(),
                s.status.clone(),
                s.invite.clone(),
                s.capturing,
                s.level,
            )
        };
        match self.screen {
            Screen::Starting => {
                egui::CentralPanel::default().show(ui, |ui| {
                    ui.centered_and_justified(|ui| ui.spinner());
                });
                return;
            }
            Screen::SignIn => {
                self.sign_in_screen(ui, busy.as_deref(), error.as_deref());
                return;
            }
            Screen::Main => {}
        }
        self.check_update();
        if self
            .channels_at
            .is_none_or(|t| t.elapsed() >= CHANNELS_EVERY)
        {
            self.refresh_channels();
        }
        ctx.request_repaint_after(CHANNELS_EVERY);
        // Open the channel you are in, or the first one.
        if self.selected.is_none() {
            let first = self
                .voice
                .as_ref()
                .map(|v| v.channel_id.clone())
                .or_else(|| self.channels.first().map(|c| c.id.clone()));
            if let Some(id) = first {
                self.select(&id);
            }
        }
        let vs = self.voice_state.lock().expect("voice state").clone();
        // While in voice, the session knows best whether you are away.
        if self.voice.as_ref().is_some_and(VoiceRun::running) && vs.connected {
            self.away = vs.away;
        }

        self.top_bar(ui, &status, error.as_deref());
        self.channel_list(ui, invite.as_deref());
        if self.settings_open {
            self.settings_window(&ctx, capturing, level, error.as_deref());
        }

        let Some(mut panel) = self.panel.take() else {
            egui::CentralPanel::default().show(ui, |ui| {
                ui.weak("Pick a channel on the left.");
            });
            return;
        };
        let channel_id = panel.channel_id().to_string();
        let mine = self.me.as_ref().and_then(|me| {
            panel
                .roster()
                .and_then(|r| r.members.into_iter().find(|m| m.user_id == me.id))
        });
        let my_group = mine.as_ref().map(|m| m.group_id.clone());
        // Out of voice, the roster says whether you are away.
        if let Some(m) = &mine
            && !self.voice.as_ref().is_some_and(VoiceRun::running)
            && self
                .away_set
                .is_none_or(|t| t.elapsed() > Duration::from_secs(3))
        {
            self.away = m.away;
        }
        let actions = RefCell::new(Vec::new());
        {
            let this = &*self;
            panel.show(
                ui,
                true,
                &mut |ui| this.voice_card(ui, &channel_id, &vs, my_group.as_deref(), &actions),
                &mut |ui, g| this.group_buttons(ui, &channel_id, &vs, g, &actions),
            );
        }
        // Keep this panel unless a click chose another channel meanwhile.
        if self.selected.as_deref() == Some(channel_id.as_str()) {
            self.panel = Some(panel);
        }
        for a in actions.into_inner() {
            self.apply(a);
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.stop_meter();
        if let Some(mut v) = self.voice.take() {
            let _ = v.tx.send(Input::Quit);
            if let Some(t) = v.thread.take() {
                let _ = t.join();
            }
        }
    }
}
