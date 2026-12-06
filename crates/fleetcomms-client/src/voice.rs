//! Being in a channel: one LiveKit room per net (own group, command net,
//! broadcast, monitored groups), push-to-talk per net, and live re-planning
//! when Fleet command moves, mutes or kicks you.

use crate::api::Api;
use crate::chat::Names;
use crate::events::{self, Update};
use crate::ptt::{self, Input, Mode};
use anyhow::{Context, Result, bail};
use fleetcomms_proto::{
    ChatKind, ChatMessage, ChatRoom, Net, NetGrant, ServerEvent, VoiceAccess, VoicePlan,
    VoicePlanRequest,
};
use livekit::prelude::*;
use std::collections::{BTreeMap, HashSet};
use std::time::Duration;
use tokio::sync::mpsc;

/// Print a line that also works while the terminal is in raw mode.
macro_rules! say {
    ($($arg:tt)*) => {{
        print!("{}\r\n", format!($($arg)*));
        let _ = std::io::Write::flush(&mut std::io::stdout());
    }};
}

pub struct JoinOptions {
    pub channel_id: String,
    pub channel_name: String,
    /// Join (or move to) this group first.
    pub join_group: Option<String>,
    /// Groups to listen in on.
    pub monitor: Vec<String>,
    pub listen_only: bool,
    /// A terminal PTT key for the own group. When unset, the bindings from
    /// `fleetcomms bind` are used, falling back to Space in the terminal.
    pub ptt_key: Option<String>,
    /// In-game overlay settings; `None` turns it off.
    pub overlay: Option<fleetcomms_overlay::Options>,
}

/// Short tag for a net, shown in the terminal and the overlay.
fn tag(net: Net) -> &'static str {
    match net {
        Net::Primary => "GRP",
        Net::Command => "CMD",
        Net::Broadcast => "ALL",
        Net::Monitor => "MON",
    }
}

fn label(g: &NetGrant) -> String {
    match g.net {
        Net::Primary => format!("{} (your group)", g.name),
        Net::Command => format!("{} (command net)", g.name),
        Net::Broadcast => g.name.clone(),
        Net::Monitor => format!("{} (monitoring)", g.name),
    }
}

/// One connected room.
struct Joined {
    /// Tells events of this connection apart from an earlier one to the same room.
    serial: u64,
    grant: NetGrant,
    room: Room,
    mic: Option<LocalAudioTrack>,
    /// identity -> display name of the others.
    people: BTreeMap<String, String>,
    /// identities of the others currently speaking.
    speaking: HashSet<String>,
}

struct Session {
    url: String,
    channel_name: String,
    me: String,
    audio: PlatformAudio,
    /// By room name.
    rooms: BTreeMap<String, Joined>,
    serial: u64,
    room_tx: mpsc::UnboundedSender<(u64, RoomEvent)>,
    /// Nets whose push-to-talk is held.
    held: HashSet<Net>,
    /// Recent chat lines for the overlay, with when they arrived.
    chat: Vec<(tokio::time::Instant, fleetcomms_overlay::ChatLine)>,
}

/// How long a chat line stays in the overlay.
const CHAT_FADE: Duration = Duration::from_secs(10);

/// Whether a chat room belongs on screen while in this channel: the
/// channel's own chats, direct messages, ad-hoc groups and org-wide ones.
fn chat_relevant(room: &ChatRoom, channel_id: &str) -> bool {
    match room.channel_id.as_deref() {
        Some(ch) => ch == channel_id,
        None => true,
    }
}

/// A short tag for the overlay.
fn chat_tag(room: &ChatRoom) -> String {
    match room.kind {
        ChatKind::Announcements => "ANN".into(),
        ChatKind::Org => "ORG".into(),
        ChatKind::Channel => "OP".into(),
        ChatKind::Command => "CMD".into(),
        ChatKind::Group => room
            .name
            .rsplit(" / ")
            .next()
            .unwrap_or("GRP")
            .chars()
            .take(10)
            .collect(),
        ChatKind::Adhoc => room.name.chars().take(10).collect(),
        ChatKind::Direct => "DM".into(),
    }
}

impl Session {
    /// Join the rooms in the plan that we are not in, leave the ones that are
    /// no longer in it, and reconnect where the access changed.
    async fn apply(&mut self, plan: VoicePlan) {
        self.url = plan.url;
        let wanted: BTreeMap<String, NetGrant> = plan
            .grants
            .into_iter()
            .map(|g| (g.room.clone(), g))
            .collect();
        let stale: Vec<String> = self
            .rooms
            .iter()
            .filter(|(r, j)| wanted.get(*r).is_none_or(|g| g.access != j.grant.access))
            .map(|(r, _)| r.clone())
            .collect();
        for r in stale {
            if let Some(j) = self.rooms.remove(&r) {
                let _ = j.room.close().await;
                if !wanted.contains_key(&r) {
                    say!("Left {}.", label(&j.grant));
                }
            }
        }
        for (r, g) in wanted {
            if let Some(j) = self.rooms.get_mut(&r) {
                j.grant = g; // Same room and access; the net or name may differ.
                continue;
            }
            match self.connect(g.clone()).await {
                Ok(j) => {
                    let how = match g.access {
                        VoiceAccess::Talk => "talk",
                        VoiceAccess::Listen => "listen only",
                    };
                    say!("Joined {}: {how}.", label(&g));
                    if matches!(g.net, Net::Primary | Net::Command) {
                        print_people(&j);
                    }
                    self.rooms.insert(r, j);
                }
                Err(e) => say!("Could not join {}: {e:#}", label(&g)),
            }
        }
        self.sync_mics();
    }

    async fn connect(&mut self, grant: NetGrant) -> Result<Joined> {
        let (room, mut events) = Room::connect(&self.url, &grant.token, RoomOptions::default())
            .await
            .context("connecting to the voice server")?;
        self.serial += 1;
        let serial = self.serial;
        let tx = self.room_tx.clone();
        tokio::spawn(async move {
            while let Some(ev) = events.recv().await {
                if tx.send((serial, ev)).is_err() {
                    break;
                }
            }
        });
        let mic = if grant.access == VoiceAccess::Talk {
            // Every room gets its own track from the same microphone; push-to-talk
            // unmutes only the track of the net being keyed.
            let track = LocalAudioTrack::create_audio_track("microphone", self.audio.rtc_source());
            room.local_participant()
                .publish_track(
                    LocalTrack::Audio(track.clone()),
                    TrackPublishOptions {
                        source: TrackSource::Microphone,
                        dtx: true,
                        red: true,
                        ..Default::default()
                    },
                )
                .await
                .context("publishing microphone")?;
            track.mute();
            Some(track)
        } else {
            None
        };
        let people = room
            .remote_participants()
            .values()
            .map(|p| (p.identity().to_string(), p.name().to_string()))
            .collect();
        Ok(Joined {
            serial,
            grant,
            room,
            mic,
            people,
            speaking: HashSet::new(),
        })
    }

    /// Unmute exactly the tracks whose net's push-to-talk is held.
    fn sync_mics(&self) {
        for j in self.rooms.values() {
            if let Some(m) = &j.mic {
                if self.held.contains(&j.grant.net) {
                    m.unmute();
                } else {
                    m.mute();
                }
            }
        }
    }

    fn can_talk(&self, net: Net) -> bool {
        self.rooms
            .values()
            .any(|j| j.grant.net == net && j.mic.is_some())
    }

    fn talk(&mut self, net: Net, on: bool) {
        if on {
            if !self.can_talk(net) {
                say!("You cannot talk on the {net} net here.");
                return;
            }
            self.held.insert(net);
            say!("[TX {}] transmitting", tag(net));
        } else if self.held.remove(&net) {
            say!("[-- {}] stopped", tag(net));
        }
        self.sync_mics();
    }

    fn by_serial(&mut self, serial: u64) -> Option<&mut Joined> {
        self.rooms.values_mut().find(|j| j.serial == serial)
    }

    /// The room whose people the overlay lists: own group, else command net, else broadcast.
    fn home(&self) -> Option<&Joined> {
        [Net::Primary, Net::Command, Net::Broadcast]
            .into_iter()
            .find_map(|n| self.rooms.values().find(|j| j.grant.net == n))
    }

    fn view(&self) -> fleetcomms_overlay::View {
        let home = self.home();
        let title = match home {
            Some(h) if h.grant.net != Net::Broadcast => {
                format!("{}/{}", self.channel_name, h.grant.name)
            }
            _ => self.channel_name.clone(),
        };
        let other_tx: Vec<&str> = self
            .held
            .iter()
            .filter(|n| **n != Net::Primary && self.can_talk(**n))
            .map(|n| tag(*n))
            .collect();
        let me = if other_tx.is_empty() {
            self.me.clone()
        } else {
            format!("{} > {}", self.me, other_tx.join("+"))
        };
        let mut rows = vec![fleetcomms_overlay::Row {
            name: me,
            speaking: self.held.iter().any(|n| self.can_talk(*n)),
            is_me: true,
        }];
        if let Some(h) = home {
            let mut others: Vec<(&String, &String)> = h.people.iter().collect();
            others.sort_by_key(|(_, name)| name.to_lowercase());
            rows.extend(
                others
                    .into_iter()
                    .map(|(id, name)| fleetcomms_overlay::Row {
                        name: name.clone(),
                        speaking: h.speaking.contains(id),
                        is_me: false,
                    }),
            );
        }
        // Whoever talks on another net shows up tagged, e.g. "CMD Ann".
        for j in self.rooms.values() {
            if home.is_some_and(|h| h.serial == j.serial) {
                continue;
            }
            for id in &j.speaking {
                if let Some(name) = j.people.get(id) {
                    rows.push(fleetcomms_overlay::Row {
                        name: format!("{} {name}", tag(j.grant.net)),
                        speaking: true,
                        is_me: false,
                    });
                }
            }
        }
        fleetcomms_overlay::View {
            title,
            rows,
            chat: self.chat.iter().map(|(_, l)| l.clone()).collect(),
        }
    }

    async fn close(&mut self) {
        for (_, j) in std::mem::take(&mut self.rooms) {
            let _ = j.room.close().await;
        }
    }
}

fn print_people(j: &Joined) {
    if j.people.is_empty() {
        say!("  nobody else is here yet");
    } else {
        let names: Vec<&str> = j.people.values().map(String::as_str).collect();
        say!("  here: {}", names.join(", "));
    }
}

/// Ask the server for the current plan. If a monitored group is no longer
/// allowed, carry on without monitoring.
async fn fetch_plan(api: &mut Api, req: &mut VoicePlanRequest) -> Result<VoicePlan> {
    match api.voice_plan(req).await {
        Ok(p) => Ok(p),
        Err(e) if !req.monitor.is_empty() && req.join_group.is_none() => {
            say!("Monitoring stopped: {e}");
            req.monitor.clear();
            api.voice_plan(req).await
        }
        Err(e) => Err(e),
    }
}

/// Print a chat message and put it in the overlay, if it belongs to this channel.
async fn show_chat(
    api: &mut Api,
    names: &mut Option<Names>,
    session: &mut Session,
    channel_id: &str,
    message: ChatMessage,
) {
    if names
        .as_ref()
        .is_none_or(|n| n.get(&message.room_id).is_none())
    {
        *names = Names::load(api).await.ok();
    }
    let Some(room) = names.as_ref().and_then(|n| n.get(&message.room_id)) else {
        return;
    };
    if !chat_relevant(room, channel_id) {
        return;
    }
    say!("{}", crate::chat::line(&crate::chat::tag(room), &message));
    session.chat.push((
        tokio::time::Instant::now(),
        fleetcomms_overlay::ChatLine {
            tag: chat_tag(room),
            from: message.author_name,
            text: message.body,
        },
    ));
    let extra = session
        .chat
        .len()
        .saturating_sub(fleetcomms_overlay::MAX_CHAT_LINES);
    session.chat.drain(..extra);
}

pub async fn join(api: &mut Api, opts: JoinOptions) -> Result<()> {
    let cfg = crate::config::Config::load()?;
    let global = match &opts.ptt_key {
        Some(_) => Vec::new(),
        None => cfg.all_bindings()?,
    };
    let has_primary = global.iter().any(|(n, _)| *n == Net::Primary);
    let term_key_name = opts.ptt_key.clone().unwrap_or_else(|| "space".into());
    let term_key = if has_primary {
        None
    } else {
        Some(ptt::parse_key(&term_key_name)?)
    };
    let me = api.user().cloned().context("no user")?;

    let mut req = VoicePlanRequest {
        channel_id: opts.channel_id.clone(),
        join_group: opts.join_group.clone(),
        monitor: opts.monitor.clone(),
        listen_only: opts.listen_only,
    };
    let plan = api.voice_plan(&req).await?;
    // Later re-plans keep the group we are in now.
    req.join_group = None;

    // Platform audio: the microphone and speakers through WebRTC's audio device
    // module (WASAPI on Windows) with echo cancellation, noise suppression and
    // gain control. Remote voices from every room play out automatically.
    let audio = PlatformAudio::new().map_err(|e| anyhow::anyhow!("audio devices: {e}"))?;
    let _ = audio.set_echo_cancellation(true, true);
    let _ = audio.set_noise_suppression(true, true);
    let _ = audio.set_auto_gain_control(true, true);

    let (room_tx, mut room_events) = mpsc::unbounded_channel();
    let mut session = Session {
        url: plan.url.clone(),
        channel_name: opts.channel_name.clone(),
        me: me.display_name.clone(),
        audio,
        rooms: BTreeMap::new(),
        serial: 0,
        room_tx,
        held: HashSet::new(),
        chat: Vec::new(),
    };
    // Chat room names, to label incoming messages. Chat is optional here.
    let mut chat_names = Names::load(api).await.ok();
    say!(
        "Connecting to {} as {} ({}).",
        opts.channel_name,
        me.display_name,
        me.role
    );
    session.apply(plan).await;
    if session.rooms.is_empty() {
        bail!("could not join any voice room");
    }

    // Live updates. Without them, moves only take effect on the next join.
    let (up_tx, mut updates) = mpsc::unbounded_channel();
    let mut events_task = None;
    let mut retry_events: Option<tokio::time::Instant> = None;
    let mut events_delay = Duration::from_secs(2);
    match api.events_endpoint().await {
        Ok((url, token)) => match events::spawn(&url, &token, up_tx.clone()).await {
            Ok(t) => events_task = Some(t),
            Err(e) => {
                say!("Live updates unavailable for now ({e:#}); retrying in the background.");
                retry_events = Some(tokio::time::Instant::now() + events_delay);
            }
        },
        Err(e) => {
            say!("Live updates unavailable for now ({e:#}); retrying in the background.");
            retry_events = Some(tokio::time::Instant::now() + events_delay);
        }
    }

    let overlay = match opts.overlay {
        Some(o) if cfg!(windows) => match fleetcomms_overlay::Overlay::start(o) {
            Ok(ov) => Some(ov),
            Err(e) => {
                say!("Overlay unavailable: {e}");
                None
            }
        },
        _ => None,
    };
    let refresh = |s: &Session| {
        if let Some(ov) = &overlay {
            ov.show(s.view());
        }
    };
    refresh(&session);

    let (tx, mut inputs) = mpsc::unbounded_channel();
    let listener = if global.is_empty() {
        None
    } else {
        Some(ptt::spawn_global(global.clone(), tx.clone())?)
    };
    let reader = ptt::spawn(term_key, tx)?;
    let leave = ptt::leave_key(term_key);
    for net in crate::config::PTT_NETS {
        if !session.can_talk(net) {
            continue;
        }
        let keys: Vec<String> = global
            .iter()
            .filter(|(n, _)| *n == net)
            .map(|(_, b)| b.describe())
            .collect();
        match (net, keys.is_empty()) {
            (Net::Primary, true) => match reader.mode {
                Mode::Hold => say!("Hold [{term_key_name}] in this window to talk to your group."),
                Mode::Toggle => say!(
                    "Press [{term_key_name}] in this window to start and stop talking to your group (this terminal cannot report key releases)."
                ),
            },
            (_, true) => {
                say!("No button for the {net} net yet: run `fleetcomms bind --net {net}`.")
            }
            (_, false) => say!(
                "Hold [{}] to talk on the {net} net, also while the game has focus.",
                keys.join(" or ")
            ),
        }
    }
    say!("Press {leave} in this window to leave.");

    let mut replan_soon = false;
    let mut fade = tokio::time::interval(Duration::from_secs(1));
    loop {
        if replan_soon {
            replan_soon = false;
            match fetch_plan(api, &mut req).await {
                Ok(p) => {
                    session.apply(p).await;
                    // A move changes which group chat is ours.
                    chat_names = Names::load(api).await.ok();
                    refresh(&session);
                }
                Err(e) if session.rooms.is_empty() => {
                    say!("{e:#}");
                    break;
                }
                Err(e) => say!("Could not update your nets: {e:#}"),
            }
            if session.rooms.is_empty() {
                say!("No voice rooms left.");
                break;
            }
        }
        tokio::select! {
            input = inputs.recv() => match input {
                Some(Input::TalkStart(net)) => { session.talk(net, true); refresh(&session); }
                Some(Input::TalkStop(net)) => { session.talk(net, false); refresh(&session); }
                Some(Input::Quit) | None => break,
            },
            ev = room_events.recv() => {
                let Some((serial, ev)) = ev else { break };
                let Some(j) = session.by_serial(serial) else { continue };
                let chatty = matches!(j.grant.net, Net::Primary | Net::Command);
                let tagname = tag(j.grant.net);
                match ev {
                    RoomEvent::ParticipantConnected(p) => {
                        if chatty {
                            say!("+ {} joined [{tagname}]", p.name());
                        }
                        j.people.insert(p.identity().to_string(), p.name().to_string());
                    }
                    RoomEvent::ParticipantDisconnected(p) => {
                        if chatty {
                            say!("- {} left [{tagname}]", p.name());
                        }
                        let id = p.identity().to_string();
                        j.people.remove(&id);
                        j.speaking.remove(&id);
                    }
                    RoomEvent::ActiveSpeakersChanged { speakers } => {
                        let names: Vec<String> = speakers
                            .iter()
                            .filter(|p| j.people.contains_key(p.identity().as_str()))
                            .map(|p| p.name().to_string())
                            .collect();
                        if !names.is_empty() {
                            say!("[{tagname}] speaking: {}", names.join(", "));
                        }
                        // Our own row follows push-to-talk, which reacts faster.
                        j.speaking = speakers
                            .iter()
                            .map(|p| p.identity().to_string())
                            .filter(|id| j.people.contains_key(id))
                            .collect();
                    }
                    RoomEvent::Reconnecting => say!("[{tagname}] connection lost, reconnecting..."),
                    RoomEvent::Reconnected => say!("[{tagname}] reconnected"),
                    RoomEvent::Disconnected { reason } => {
                        let room = j.grant.room.clone();
                        let name = label(&j.grant);
                        session.rooms.remove(&room);
                        say!("Disconnected from {name} ({reason:?}).");
                        // Usually a move or a removal: see what we may be on now.
                        replan_soon = true;
                    }
                    _ => {}
                }
                refresh(&session);
            },
            up = updates.recv() => match up {
                Some(Update::Event(ServerEvent::PlanChanged { channel_id })) if channel_id == opts.channel_id => {
                    replan_soon = true;
                }
                Some(Update::Event(ServerEvent::Kicked { channel_id })) if channel_id == opts.channel_id => {
                    say!("You were removed from {} by Fleet command.", opts.channel_name);
                    break;
                }
                Some(Update::Event(ServerEvent::Muted { channel_id, muted })) if channel_id == opts.channel_id => {
                    if muted {
                        say!("You were muted in {}: you can listen but not talk.", opts.channel_name);
                    } else {
                        say!("You were unmuted in {}.", opts.channel_name);
                    }
                }
                Some(Update::Event(ServerEvent::Chat { message })) => {
                    show_chat(api, &mut chat_names, &mut session, &opts.channel_id, message).await;
                    refresh(&session);
                }
                Some(Update::Event(ServerEvent::ChatRoomsChanged)) => {
                    chat_names = Names::load(api).await.ok();
                }
                Some(Update::Event(_)) => {}
                Some(Update::Closed) | None => {
                    events_task = None;
                    // Something may have changed while the socket was down.
                    replan_soon = true;
                    retry_events = Some(tokio::time::Instant::now() + events_delay);
                }
            },
            _ = fade.tick(), if !session.chat.is_empty() => {
                let before = session.chat.len();
                session.chat.retain(|(at, _)| at.elapsed() < CHAT_FADE);
                if session.chat.len() != before {
                    refresh(&session);
                }
            },
            _ = async {
                match retry_events {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            } => {
                retry_events = None;
                let opened = match api.events_endpoint().await {
                    Ok((url, token)) => events::spawn(&url, &token, up_tx.clone()).await,
                    Err(e) => Err(e),
                };
                match opened {
                    Ok(t) => {
                        events_task = Some(t);
                        events_delay = Duration::from_secs(2);
                        replan_soon = true;
                    }
                    Err(e) => {
                        tracing::debug!(error = %e, "events socket");
                        events_delay = (events_delay * 2).min(Duration::from_secs(60));
                        retry_events = Some(tokio::time::Instant::now() + events_delay);
                    }
                }
            },
        }
    }

    // Stop the input threads and restore the terminal before anything else prints.
    drop(listener);
    drop(reader);
    drop(overlay);
    if let Some(t) = events_task {
        t.abort();
    }
    session.close().await;
    say!("Left {}.", opts.channel_name);
    Ok(())
}
