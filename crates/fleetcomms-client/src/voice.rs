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
use livekit::e2ee::key_provider::{KeyProvider, KeyProviderOptions};
use livekit::e2ee::{E2eeOptions, EncryptionType};
use livekit::prelude::*;
use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;

/// A line about the session: printed in the terminal (also while it is in
/// raw mode), or added to the app window's voice log.
macro_rules! say {
    ($($arg:tt)*) => {{
        crate::voice::emit(format!($($arg)*));
    }};
}

/// Where the app window wants the session's lines, while one runs from it.
type Sink = (Arc<Mutex<VoiceState>>, Repaint);
static SINK: Mutex<Option<Sink>> = Mutex::new(None);

/// Asks the window to draw again after the state changed.
pub type Repaint = Arc<dyn Fn() + Send + Sync>;

/// Lines the window's voice log keeps.
const LOG_LINES: usize = 60;

pub(crate) fn emit(line: String) {
    let sink = SINK.lock().expect("voice sink").clone();
    match sink {
        Some((state, repaint)) => {
            // The window shows talking and speakers live; the log keeps the rest.
            if line.starts_with("[TX ") || line.starts_with("[-- ") || line.contains("] speaking: ")
            {
                return;
            }
            {
                let mut st = state.lock().expect("voice state");
                st.log.push(line);
                let extra = st.log.len().saturating_sub(LOG_LINES);
                st.log.drain(..extra);
            }
            repaint();
        }
        None => {
            print!("{line}\r\n");
            let _ = std::io::Write::flush(&mut std::io::stdout());
        }
    }
}

/// Where a voice session takes its input from and shows what happens.
pub enum Host {
    /// The terminal: keys from it, lines printed to it.
    Terminal,
    /// The app window: its buttons send input, it draws [`VoiceState`].
    Window(WindowHost),
}

pub struct WindowHost {
    pub inputs: mpsc::UnboundedReceiver<Input>,
    /// For the global buttons and the microphone meter.
    pub input_tx: mpsc::UnboundedSender<Input>,
    pub state: Arc<Mutex<VoiceState>>,
    pub repaint: Repaint,
}

/// What the app window shows about the voice session.
#[derive(Debug, Clone, Default)]
pub struct VoiceState {
    pub channel_id: String,
    /// Connected to at least one net.
    pub connected: bool,
    pub nets: Vec<NetState>,
    /// The nets you are transmitting on now.
    pub transmitting: Vec<Net>,
    /// Voice activation hears you and sends to your group.
    pub vad_talking: bool,
    /// The channel allows voice activation.
    pub vad_allowed: bool,
    /// The microphone meter for voice activation runs.
    pub vad_on: bool,
    pub away: bool,
    /// Your group's id, and the groups you monitor.
    pub group_id: Option<String>,
    pub monitoring: Vec<String>,
    /// The saved push-to-talk buttons by net, described.
    pub ptt: Vec<(Net, String)>,
    pub log: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct NetState {
    pub net: Net,
    pub name: String,
    pub talk: bool,
    pub people: Vec<Person>,
}

#[derive(Debug, Clone)]
pub struct Person {
    pub name: String,
    pub speaking: bool,
    pub away: bool,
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

/// The microphones and headphones (or speakers) voice can use.
#[derive(Debug, Clone, Default)]
pub struct AudioDevices {
    pub microphones: Vec<crate::config::AudioDevice>,
    pub headphones: Vec<crate::config::AudioDevice>,
}

/// List the audio devices. Opens the audio system briefly when no voice
/// session holds it.
pub fn audio_devices() -> Result<AudioDevices> {
    let audio = PlatformAudio::new().map_err(|e| anyhow::anyhow!("audio devices: {e}"))?;
    let dev = |id: &str, name: &str| crate::config::AudioDevice {
        id: id.to_string(),
        name: name.to_string(),
    };
    Ok(AudioDevices {
        microphones: audio
            .recording_devices()
            .map(|d| dev(d.id.as_str(), &d.name))
            .collect(),
        headphones: audio
            .playout_devices()
            .map(|d| dev(d.id.as_str(), &d.name))
            .collect(),
    })
}

/// The listed device that is the saved one: same id, else same name.
pub fn find_device<'a>(
    list: &'a [crate::config::AudioDevice],
    saved: &crate::config::AudioDevice,
) -> Option<&'a crate::config::AudioDevice> {
    list.iter()
        .find(|d| d.id == saved.id)
        .or_else(|| list.iter().find(|d| d.name == saved.name))
}

/// Use the saved microphone and headphones. `live` switches devices of a
/// running session. Returns lines about what happened.
fn use_devices(
    audio: &PlatformAudio,
    saved: &crate::config::AudioSettings,
    live: bool,
) -> Vec<String> {
    let mut lines = Vec::new();
    let list = AudioDevices {
        microphones: audio
            .recording_devices()
            .map(|d| crate::config::AudioDevice {
                id: d.id.as_str().to_string(),
                name: d.name.clone(),
            })
            .collect(),
        headphones: audio
            .playout_devices()
            .map(|d| crate::config::AudioDevice {
                id: d.id.as_str().to_string(),
                name: d.name.clone(),
            })
            .collect(),
    };
    if let Some(want) = &saved.microphone {
        match find_device(&list.microphones, want) {
            Some(d) => {
                let id = RecordingDeviceId::from_unchecked_guid(&d.id);
                let r = if live {
                    audio.switch_recording_device(&id)
                } else {
                    audio.set_recording_device(&id)
                };
                match r {
                    Ok(()) => lines.push(format!("Microphone: {}", d.name)),
                    Err(e) => lines.push(format!("Could not use the microphone {}: {e}", d.name)),
                }
            }
            None => lines.push(format!(
                "The microphone {} is not plugged in; using the Windows default.",
                want.name
            )),
        }
    }
    if let Some(want) = &saved.headphones {
        match find_device(&list.headphones, want) {
            Some(d) => {
                let id = PlayoutDeviceId::from_unchecked_guid(&d.id);
                let r = if live {
                    audio.switch_playout_device(&id)
                } else {
                    audio.set_playout_device(&id)
                };
                match r {
                    Ok(()) => lines.push(format!("Headphones: {}", d.name)),
                    Err(e) => lines.push(format!("Could not use the headphones {}: {e}", d.name)),
                }
            }
            None => lines.push(format!(
                "The headphones {} are not plugged in; using the Windows default.",
                want.name
            )),
        }
    }
    lines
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
    /// The room's frame keys (from its MLS group), and the epoch in use.
    keys: KeyProvider,
    epoch: u64,
}

/// LiveKit keeps 16 keys; an epoch uses slot `epoch % 16`.
fn key_index(epoch: u64) -> i32 {
    (epoch % 16) as i32
}

/// Send with the key in `index` from now on.
fn use_key_index(room: &Room, index: i32) {
    let me = room.local_participant().identity();
    for ((who, _), cryptor) in room.e2ee_manager().frame_cryptors() {
        if who == me {
            cryptor.set_key_index(index);
        }
    }
}

struct Session {
    /// For end-to-end encryption keys.
    api: Api,
    url: String,
    channel_name: String,
    me: String,
    me_id: String,
    audio: PlatformAudio,
    /// By room name.
    rooms: BTreeMap<String, Joined>,
    /// The rooms of the last plan (some may wait for keys).
    wanted: HashSet<String>,
    serial: u64,
    room_tx: mpsc::UnboundedSender<(u64, RoomEvent)>,
    /// Nets whose push-to-talk is held.
    held: HashSet<Net>,
    /// Recent chat lines for the overlay, with when they arrived.
    chat: Vec<(tokio::time::Instant, fleetcomms_overlay::ChatLine)>,
    /// Chats others wrote in lately, newest first: the overlay's text box
    /// offers them and starts on the newest.
    recent: Vec<String>,
    recent_at: Option<tokio::time::Instant>,
    /// Voice activation hears speech right now.
    vad: bool,
    /// The channel allows voice activation.
    vad_allowed: bool,
    /// User ids of people who set themselves away.
    away: HashSet<String>,
    me_away: bool,
    /// How long chat lines stay in the overlay.
    chat_fade: Duration,
    /// The voice activation meter runs.
    vad_on: bool,
}

/// Whether a chat room belongs on screen while in this channel: the
/// channel's own chats, direct messages, ad-hoc groups and org-wide ones.
pub(crate) fn chat_relevant(room: &ChatRoom, channel_id: &str) -> bool {
    match room.channel_id.as_deref() {
        Some(ch) => ch == channel_id,
        None => true,
    }
}

/// How long the overlay's text box starts on the chat that last spoke.
const REPLY_WINDOW: Duration = Duration::from_secs(120);

/// The chats the overlay's text box offers, as (room id, label), and which
/// to start on: your group, the command and channel chats, chats others
/// wrote in lately, then the org chat. Only chats you may post in.
fn typing_targets(
    names: &Names,
    channel_id: &str,
    my_group: Option<&str>,
    recent: &[String],
    reply: bool,
) -> (Vec<(String, String)>, usize) {
    let postable = |r: &&ChatRoom| r.access.post && !r.archived && chat_relevant(r, channel_id);
    let mine = my_group.map(|g| format!("g_{g}"));
    let rank = |r: &ChatRoom| -> Option<usize> {
        match r.kind {
            ChatKind::Group if Some(&r.id) == mine.as_ref() => Some(0),
            ChatKind::Command => Some(1),
            ChatKind::Channel => Some(2),
            ChatKind::Org => Some(4),
            _ => None,
        }
    };
    let mut fixed: Vec<(usize, &ChatRoom)> = names
        .rooms()
        .filter(postable)
        .filter_map(|r| rank(r).map(|k| (k, r)))
        .collect();
    fixed.sort_by_key(|(k, _)| *k);
    let mut out: Vec<&ChatRoom> = fixed
        .iter()
        .filter(|(k, _)| *k < 4)
        .map(|(_, r)| *r)
        .collect();
    for id in recent {
        if let Some(r) = names.get(id).filter(postable)
            && !out.iter().any(|o| o.id == r.id)
        {
            out.push(r);
        }
    }
    out.extend(fixed.iter().filter(|(k, _)| *k >= 4).map(|(_, r)| *r));
    out.dedup_by(|a, b| a.id == b.id);
    let selected = if reply {
        recent
            .first()
            .and_then(|id| out.iter().position(|r| &r.id == id))
            .unwrap_or(0)
    } else {
        0
    };
    let targets = out
        .into_iter()
        .map(|r| {
            let label = match r.kind {
                ChatKind::Group => format!("GRP {}", chat_tag(r)),
                ChatKind::Direct => format!("DM {}", r.name),
                ChatKind::Adhoc => format!("ADH {}", chat_tag(r)),
                _ => chat_tag(r),
            };
            (r.id.clone(), label)
        })
        .collect();
    (targets, selected)
}

/// How a chat is named when read aloud.
fn spoken_room(room: &ChatRoom) -> String {
    match room.kind {
        ChatKind::Announcements => "announcement".into(),
        ChatKind::Org => "org chat".into(),
        ChatKind::Channel => "op chat".into(),
        ChatKind::Command => "command".into(),
        ChatKind::Group => "group".into(),
        ChatKind::Adhoc => room.name.clone(),
        ChatKind::Direct => "direct".into(),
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
        self.vad_allowed = plan.voice_activation;
        if !self.vad_allowed {
            self.vad = false;
        }
        // Every voice room is end-to-end encrypted with its group's key.
        let rooms: Vec<String> = plan.grants.iter().map(|g| g.room.clone()).collect();
        self.wanted = rooms.iter().cloned().collect();
        if let Err(e) = self.api.e2ee_sync(&rooms).await {
            say!("Encryption keys: {e:#}");
        }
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
        // No key, no voice: never fall back to unencrypted audio.
        let k = self.api.e2ee()?.keys(&grant.room).context(
            "waiting for its encryption key (someone in it adds this device when they are online)",
        )?;
        let index = key_index(k.epoch);
        let keys = KeyProvider::with_shared_key(KeyProviderOptions::default(), k.voice.to_vec());
        keys.set_shared_key(k.voice.to_vec(), index);
        // RoomOptions is non-exhaustive: start from the defaults.
        let mut options = RoomOptions::default();
        options.encryption = Some(E2eeOptions {
            encryption_type: EncryptionType::Gcm,
            key_provider: keys.clone(),
        });
        let (room, mut events) = Room::connect(&self.url, &grant.token, options)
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
            use_key_index(&room, index);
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
            keys,
            epoch: k.epoch,
        })
    }

    /// A room's group key changed. Returns true when a room we could not
    /// join (no key then) may be joined now.
    fn rekey(&mut self, room: &str) -> bool {
        let Ok(e) = self.api.e2ee() else { return false };
        let Some(k) = e.keys(room) else { return false };
        let Some(j) = self.rooms.get_mut(room) else {
            return self.wanted.contains(room);
        };
        if j.epoch == k.epoch
            && j.keys.get_shared_key(key_index(k.epoch)).as_deref() == Some(&k.voice[..])
        {
            return false;
        }
        let index = key_index(k.epoch);
        j.keys.set_shared_key(k.voice.to_vec(), index);
        j.epoch = k.epoch;
        // Everyone gets the new key at about the same time; give them a
        // moment before sending with it.
        let room = j.room.e2ee_manager().clone();
        let me = j.room.local_participant().identity();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            for ((who, _), cryptor) in room.frame_cryptors() {
                if who == me {
                    cryptor.set_key_index(index);
                }
            }
        });
        false
    }

    /// Voice activation transmits on your group: allowed here, hearing
    /// speech, and you are not away.
    fn vad_talking(&self) -> bool {
        self.vad && self.vad_allowed && !self.me_away
    }

    /// Unmute exactly the tracks whose net's push-to-talk is held, and your
    /// group's while voice activation hears you.
    fn sync_mics(&self) {
        for j in self.rooms.values() {
            if let Some(m) = &j.mic {
                if self.held.contains(&j.grant.net)
                    || (j.grant.net == Net::Primary && self.vad_talking())
                {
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
            speaking: self.held.iter().any(|n| self.can_talk(*n))
                || (self.vad_talking() && self.can_talk(Net::Primary)),
            is_me: true,
            away: self.me_away,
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
                        away: self.away.contains(id),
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
                        away: false,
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

    /// What the app window shows; the log is kept as it is.
    fn fill(&self, st: &mut VoiceState, req: &VoicePlanRequest) {
        st.connected = !self.rooms.is_empty();
        let order = |n: Net| match n {
            Net::Primary => 0,
            Net::Command => 1,
            Net::Broadcast => 2,
            Net::Monitor => 3,
        };
        let mut rooms: Vec<&Joined> = self.rooms.values().collect();
        rooms.sort_by_key(|j| (order(j.grant.net), j.grant.name.to_lowercase()));
        st.nets = rooms
            .into_iter()
            .map(|j| {
                let mut people: Vec<Person> = j
                    .people
                    .iter()
                    .map(|(id, name)| Person {
                        name: name.clone(),
                        speaking: j.speaking.contains(id),
                        away: self.away.contains(id),
                    })
                    .collect();
                people.sort_by_key(|p| p.name.to_lowercase());
                NetState {
                    net: j.grant.net,
                    name: j.grant.name.clone(),
                    talk: j.mic.is_some(),
                    people,
                }
            })
            .collect();
        st.transmitting = self
            .held
            .iter()
            .copied()
            .filter(|n| self.can_talk(*n))
            .collect();
        st.vad_talking = self.vad_talking() && self.can_talk(Net::Primary);
        st.vad_allowed = self.vad_allowed;
        st.vad_on = self.vad_on;
        st.away = self.me_away;
        st.group_id = self.my_group().map(str::to_string);
        st.monitoring = req.monitor.clone();
    }

    /// A line from Fleetcomms itself in the overlay's chat area.
    fn note(&mut self, text: String) {
        self.chat.push((
            tokio::time::Instant::now(),
            fleetcomms_overlay::ChatLine {
                tag: "!".into(),
                from: "Fleetcomms".into(),
                text,
            },
        ));
        let extra = self
            .chat
            .len()
            .saturating_sub(fleetcomms_overlay::MAX_CHAT_LINES);
        self.chat.drain(..extra);
    }

    /// The group you are in, if any.
    fn my_group(&self) -> Option<&str> {
        self.rooms
            .values()
            .find(|j| j.grant.net == Net::Primary)
            .map(|j| j.grant.id.as_str())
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

/// Print a chat message, put it in the overlay and read it aloud, if it
/// belongs to this channel.
async fn show_chat(
    api: &mut Api,
    names: &mut Option<Names>,
    session: &mut Session,
    speaker: Option<&fleetcomms_overlay::Speaker>,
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
    if message.author_id != session.me_id {
        session.recent.retain(|id| *id != room.id);
        session.recent.insert(0, room.id.clone());
        session.recent.truncate(5);
        session.recent_at = Some(tokio::time::Instant::now());
        if let Some(sp) = speaker {
            sp.say(&if message.picture.is_some() {
                format!(
                    "{} posted a picture in {}. {}",
                    message.author_name,
                    spoken_room(room),
                    message.body
                )
            } else {
                format!(
                    "{}, {}: {}",
                    message.author_name,
                    spoken_room(room),
                    message.body
                )
            });
        }
    }
    session.chat.push((
        tokio::time::Instant::now(),
        fleetcomms_overlay::ChatLine {
            tag: chat_tag(room),
            text: crate::chat::text(&message),
            from: message.author_name,
        },
    ));
    let extra = session
        .chat
        .len()
        .saturating_sub(fleetcomms_overlay::MAX_CHAT_LINES);
    session.chat.drain(..extra);
}

/// Who in the channel is away, and whether you are.
async fn load_away(api: &mut Api, channel_id: &str, me: &str) -> (HashSet<String>, bool) {
    match api.roster(channel_id).await {
        Ok(r) => {
            let away: HashSet<String> = r
                .members
                .into_iter()
                .filter(|m| m.away)
                .map(|m| m.user_id)
                .collect();
            let me_away = away.contains(me);
            (away, me_away)
        }
        Err(_) => (HashSet::new(), false),
    }
}

/// Start or stop the microphone meter for voice activation, as the user's
/// setting and the channel's rule say. Returns a line to print on a change.
fn sync_meter(
    meter: &mut Option<fleetcomms_input::MicMeter>,
    want: bool,
    allowed: bool,
    threshold_db: f32,
    mic: Option<String>,
    tx: &mpsc::UnboundedSender<Input>,
) -> Option<String> {
    match (want && allowed, meter.is_some()) {
        (true, false) => {
            let tx = tx.clone();
            let mut gate = fleetcomms_input::VoiceGate::new(threshold_db);
            match fleetcomms_input::mic_levels(mic.as_deref(), move |db| {
                if let Some(open) = gate.feed(db, std::time::Instant::now()) {
                    let _ = tx.send(Input::Vad(open));
                }
            }) {
                Ok(m) => {
                    *meter = Some(m);
                    Some(format!(
                        "Voice activation on: you transmit to your group while you speak (threshold {threshold_db:.0} dB)."
                    ))
                }
                Err(e) => Some(format!("Voice activation unavailable: {e:#}")),
            }
        }
        (false, true) => {
            *meter = None;
            let _ = tx.send(Input::Vad(false));
            want.then(|| {
                "This channel is push-to-talk only now: voice activation is off.".to_string()
            })
        }
        (false, false) if want => {
            Some("This channel is push-to-talk only: voice activation is off here.".into())
        }
        _ => None,
    }
}

/// The chosen microphone's name, for the voice activation meter.
fn mic_name(cfg: &crate::config::Config) -> Option<String> {
    cfg.audio.microphone.as_ref().map(|d| d.name.clone())
}

/// Post a message typed in the overlay or sent by a button. It shows up
/// through the live updates like everyone else's; failures show in the
/// overlay and the terminal.
async fn post(api: &mut Api, session: &mut Session, room: &str, text: &str) {
    if let Err(e) = api.chat_post(room, text).await {
        say!("Chat message not sent: {e:#}");
        session.note(format!("not sent: {e}"));
    }
}

/// Clears the window's sink when the session ends, however it ends.
struct SinkGuard;

impl Drop for SinkGuard {
    fn drop(&mut self) {
        *SINK.lock().expect("voice sink") = None;
    }
}

pub async fn join(api: &mut Api, opts: JoinOptions, host: Host) -> Result<()> {
    let cfg = crate::config::Config::load()?;
    let global = match &opts.ptt_key {
        Some(_) => Vec::new(),
        None => cfg.all_bindings()?,
    };
    let (window, mut inputs, tx) = match host {
        Host::Terminal => {
            let (tx, rx) = mpsc::unbounded_channel();
            (None, rx, tx)
        }
        Host::Window(w) => {
            *SINK.lock().expect("voice sink") = Some((w.state.clone(), w.repaint.clone()));
            {
                let mut st = w.state.lock().expect("voice state");
                *st = VoiceState {
                    channel_id: opts.channel_id.clone(),
                    ptt: global.iter().map(|(n, b)| (*n, b.describe())).collect(),
                    log: std::mem::take(&mut st.log),
                    ..Default::default()
                };
            }
            (Some((w.state, w.repaint)), w.inputs, w.input_tx)
        }
    };
    let _sink = SinkGuard;
    let has_primary = global.iter().any(|(n, _)| *n == Net::Primary);
    let term_key_name = opts.ptt_key.clone().unwrap_or_else(|| "space".into());
    // The window has its own talk button; the terminal falls back to a key.
    let term_key = if has_primary || window.is_some() {
        None
    } else {
        Some(ptt::parse_key(&term_key_name)?)
    };
    let me = api.user().context("no user")?;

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
    for line in use_devices(&audio, &cfg.audio, false) {
        say!("{line}");
    }

    let (room_tx, mut room_events) = mpsc::unbounded_channel();
    let mut session = Session {
        api: api.clone(),
        url: plan.url.clone(),
        channel_name: opts.channel_name.clone(),
        me: me.display_name.clone(),
        me_id: me.id.clone(),
        audio,
        rooms: BTreeMap::new(),
        wanted: HashSet::new(),
        serial: 0,
        room_tx,
        held: HashSet::new(),
        chat: Vec::new(),
        recent: Vec::new(),
        recent_at: None,
        vad: false,
        vad_allowed: false,
        away: HashSet::new(),
        me_away: false,
        chat_fade: Duration::from_secs(cfg.chat.overlay_secs.clamp(
            *crate::config::OVERLAY_SECS.start(),
            *crate::config::OVERLAY_SECS.end(),
        ) as u64),
        vad_on: false,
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
    (session.away, session.me_away) = load_away(api, &opts.channel_id, &me.id).await;

    // Live updates. Without them, moves only take effect on the next join.
    let (up_tx, mut updates) = mpsc::unbounded_channel();
    let mut events_task = None;
    let mut retry_events: Option<tokio::time::Instant> = None;
    let mut events_delay = Duration::from_secs(2);
    match api.events_endpoint().await {
        Ok((url, token)) => match events::spawn(api, &url, &token, up_tx.clone()).await {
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
    let refresh = |s: &Session, req: &VoicePlanRequest| {
        if let Some(ov) = &overlay {
            ov.show(s.view());
        }
        if let Some((state, repaint)) = &window {
            s.fill(&mut state.lock().expect("voice state"), req);
            repaint();
        }
    };
    refresh(&session, &req);

    // Typing needs the overlay; canned messages and speech work without it.
    let hotkey = if overlay.is_some() {
        cfg.chat.hotkey()?
    } else {
        None
    };
    let canned = cfg.chat.canned()?;
    let speaker = if cfg.chat.speak {
        match fleetcomms_overlay::Speaker::start(cfg.chat.speak_rate, cfg.chat.speak_volume) {
            Ok(s) => Some(s),
            Err(e) => {
                say!("Text-to-speech unavailable: {e:#}");
                None
            }
        }
    } else {
        None
    };

    let actions = ptt::Actions {
        talk: global.clone(),
        hotkey,
        canned: canned.iter().map(|(b, _)| *b).collect(),
    };
    let listener = if actions.is_empty() {
        None
    } else {
        match ptt::spawn_global(actions, tx.clone()) {
            Ok(l) => Some(l),
            Err(e) if global.is_empty() => {
                say!("Chat buttons unavailable: {e:#}");
                None
            }
            Err(e) => return Err(e),
        }
    };
    let typed_tx = tx.clone();
    let vad_tx = tx.clone();
    let reader = match window {
        None => Some(ptt::spawn(term_key, tx)?),
        Some(_) => None,
    };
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
            (Net::Primary, true) => match reader.as_ref().map(|r| r.mode) {
                Some(Mode::Hold) => {
                    say!("Hold [{term_key_name}] in this window to talk to your group.")
                }
                Some(Mode::Toggle) => say!(
                    "Press [{term_key_name}] in this window to start and stop talking to your group (this terminal cannot report key releases)."
                ),
                None => say!(
                    "Hold the talk button to talk to your group, or set a push-to-talk button in Settings to talk while in game."
                ),
            },
            (_, true) if window.is_some() => {
                say!("No button for the {net} net yet: set one in Settings.")
            }
            (_, true) => {
                say!("No button for the {net} net yet: run `fleetcomms bind --net {net}`.")
            }
            (_, false) => say!(
                "Hold [{}] to talk on the {net} net, also while the game has focus.",
                keys.join(" or ")
            ),
        }
    }
    if listener.is_some() {
        if let Some(h) = hotkey {
            say!(
                "Press {} in game to type in chat (Enter sends, Esc cancels, Tab picks the chat).",
                h.describe()
            );
        }
        for (b, c) in &canned {
            say!(
                "{} sends \"{}\" to the {} chat.",
                b.describe(),
                c.text,
                c.to.tag()
            );
        }
    }
    if speaker.is_some() {
        say!("Incoming chat is read aloud.");
    }
    let vad_wanted = cfg.voice.activation && !opts.listen_only;
    let mut meter: Option<fleetcomms_input::MicMeter> = None;
    let mut meter_allowed = session.vad_allowed;
    if let Some(line) = sync_meter(
        &mut meter,
        vad_wanted,
        session.vad_allowed,
        cfg.voice.threshold_db,
        mic_name(&cfg),
        &vad_tx,
    ) {
        say!("{line}");
    }
    if window.is_none() {
        if leave != "a" {
            say!(
                "Press a in this window to set yourself {}.",
                if session.me_away { "back" } else { "away" }
            );
        }
        say!("Press {leave} in this window to leave.");
    }
    session.vad_on = meter.is_some();
    refresh(&session, &req);
    let mut typing_rooms: Option<Vec<String>> = None;
    // Shift+Enter that sends a message must not open the box again.
    let mut typed_at: Option<tokio::time::Instant> = None;

    let mut replan_soon = false;
    let mut fade = tokio::time::interval(Duration::from_secs(1));
    // Rooms whose encryption keys changed (synced by the events task).
    let mut rekeyed: tokio::sync::broadcast::Receiver<String> = api.e2ee()?.subscribe();
    loop {
        if replan_soon {
            replan_soon = false;
            let got = fetch_plan(api, &mut req).await;
            // A move is asked for once; later plans keep the group we are in.
            req.join_group = None;
            match got {
                Ok(p) => {
                    session.apply(p).await;
                    if session.vad_allowed != meter_allowed {
                        meter_allowed = session.vad_allowed;
                        if let Some(line) = sync_meter(
                            &mut meter,
                            vad_wanted,
                            session.vad_allowed,
                            cfg.voice.threshold_db,
                            mic_name(&cfg),
                            &vad_tx,
                        ) {
                            say!("{line}");
                        }
                        session.vad_on = meter.is_some();
                    }
                    (session.away, session.me_away) =
                        load_away(api, &opts.channel_id, &session.me_id).await;
                    // A move changes which group chat is ours.
                    chat_names = Names::load(api).await.ok();
                    refresh(&session, &req);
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
                Some(Input::TalkStart(net)) => { session.talk(net, true); refresh(&session, &req); }
                Some(Input::TalkStop(net)) => { session.talk(net, false); refresh(&session, &req); }
                Some(Input::TypeChat) => {
                    let Some(ov) = &overlay else { continue };
                    if typing_rooms.is_some()
                        || typed_at.is_some_and(|t| t.elapsed() < Duration::from_millis(500))
                    {
                        continue;
                    }
                    if chat_names.is_none() {
                        chat_names = Names::load(api).await.ok();
                    }
                    let Some(names) = &chat_names else {
                        session.note("chat is unavailable right now".into());
                        refresh(&session, &req);
                        continue;
                    };
                    let reply = session.recent_at.is_some_and(|t| t.elapsed() < REPLY_WINDOW);
                    let (targets, selected) = typing_targets(
                        names,
                        &opts.channel_id,
                        session.my_group(),
                        &session.recent,
                        reply,
                    );
                    if targets.is_empty() {
                        session.note("no chat you can write in here".into());
                        refresh(&session, &req);
                        continue;
                    }
                    let (ids, labels): (Vec<String>, Vec<String>) = targets.into_iter().unzip();
                    typing_rooms = Some(ids);
                    let tx = typed_tx.clone();
                    ov.type_chat(
                        fleetcomms_overlay::Prompt { targets: labels, selected },
                        move |done| {
                            let _ = tx.send(Input::Typed(done));
                        },
                    );
                }
                Some(Input::Typed(done)) => {
                    typed_at = Some(tokio::time::Instant::now());
                    let rooms = typing_rooms.take().unwrap_or_default();
                    if let fleetcomms_overlay::TypingDone::Send(t) = done
                        && let Some(room) = rooms.get(t.target)
                    {
                        post(api, &mut session, room, &t.text).await;
                    }
                    refresh(&session, &req);
                }
                Some(Input::Canned(i)) => {
                    if let Some((_, c)) = canned.get(i) {
                        let room = match c.to {
                            crate::config::CannedTo::Group => {
                                session.my_group().map(|g| format!("g_{g}"))
                            }
                            crate::config::CannedTo::Command => Some(format!("k_{}", opts.channel_id)),
                            crate::config::CannedTo::Channel => Some(format!("c_{}", opts.channel_id)),
                            crate::config::CannedTo::Org => Some("org".into()),
                        };
                        match room {
                            Some(room) => post(api, &mut session, &room, &c.text).await,
                            None => session.note(format!("\"{}\" not sent: you are not in a group", c.text)),
                        }
                        refresh(&session, &req);
                    }
                }
                Some(Input::Vad(open)) => {
                    if session.vad != open {
                        session.vad = open;
                        session.sync_mics();
                        refresh(&session, &req);
                    }
                }
                Some(Input::ToggleAway) => {
                    let away = !session.me_away;
                    match api.set_away(away).await {
                        Ok(()) => {
                            session.me_away = away;
                            say!("{}", if away { "You are away. Press a when you are back." } else { "You are back." });
                            session.sync_mics();
                        }
                        Err(e) => say!("Could not change your status: {e:#}"),
                    }
                    refresh(&session, &req);
                }
                Some(Input::MoveTo(group)) => {
                    req.join_group = Some(group);
                    replan_soon = true;
                }
                Some(Input::Monitor(groups)) => {
                    req.monitor = groups;
                    replan_soon = true;
                }
                Some(Input::AudioDevices) => {
                    match crate::config::Config::load() {
                        Ok(c) => {
                            for line in use_devices(&session.audio, &c.audio, true) {
                                say!("{line}");
                            }
                            if c.audio.microphone.is_none() && c.audio.headphones.is_none() {
                                say!("Using the Windows default microphone and headphones from the next join.");
                            }
                            // The meter follows the microphone.
                            if meter.is_some() {
                                meter = None;
                                let _ = sync_meter(
                                    &mut meter,
                                    vad_wanted,
                                    session.vad_allowed,
                                    cfg.voice.threshold_db,
                                    mic_name(&c),
                                    &vad_tx,
                                );
                            }
                        }
                        Err(e) => say!("{e:#}"),
                    }
                }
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
                refresh(&session, &req);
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
                    show_chat(
                        api,
                        &mut chat_names,
                        &mut session,
                        speaker.as_ref(),
                        &opts.channel_id,
                        message,
                    )
                    .await;
                    refresh(&session, &req);
                }
                Some(Update::Event(ServerEvent::ChatRoomsChanged)) => {
                    chat_names = Names::load(api).await.ok();
                }
                Some(Update::Event(ServerEvent::Away { user_id, away })) => {
                    if user_id == session.me_id {
                        session.me_away = away;
                        session.sync_mics();
                    }
                    if away {
                        session.away.insert(user_id);
                    } else {
                        session.away.remove(&user_id);
                    }
                    refresh(&session, &req);
                }
                Some(Update::Event(_)) => {}
                Some(Update::Closed) | None => {
                    events_task = None;
                    // Something may have changed while the socket was down.
                    replan_soon = true;
                    retry_events = Some(tokio::time::Instant::now() + events_delay);
                }
            },
            changed = rekeyed.recv() => match changed {
                Ok(room) => {
                    if session.rekey(&room) {
                        replan_soon = true;
                    }
                }
                // Missed some: check every room.
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    let rooms: Vec<String> = session.wanted.iter().cloned().collect();
                    for room in rooms {
                        if session.rekey(&room) {
                            replan_soon = true;
                        }
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {}
            },
            _ = fade.tick(), if !session.chat.is_empty() => {
                let before = session.chat.len();
                let fade = session.chat_fade;
                session.chat.retain(|(at, _)| at.elapsed() < fade);
                if session.chat.len() != before {
                    refresh(&session, &req);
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
                    Ok((url, token)) => events::spawn(api, &url, &token, up_tx.clone()).await,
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
    drop(meter);
    drop(listener);
    drop(reader);
    drop(overlay);
    drop(speaker);
    if let Some(t) = events_task {
        t.abort();
    }
    session.close().await;
    say!("Left {}.", opts.channel_name);
    if let Some((state, repaint)) = &window {
        let mut st = state.lock().expect("voice state");
        st.connected = false;
        st.nets.clear();
        st.transmitting.clear();
        st.vad_talking = false;
        drop(st);
        repaint();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use fleetcomms_proto::ChatAccess;

    fn room(id: &str, kind: ChatKind, name: &str, channel: Option<&str>, post: bool) -> ChatRoom {
        ChatRoom {
            id: id.into(),
            kind,
            name: name.into(),
            channel_id: channel.map(Into::into),
            access: ChatAccess {
                read: true,
                post,
                admin: false,
                pictures: false,
            },
            slow_mode_secs: 0,
            retention_days: None,
            archived: false,
            last_message_id: None,
            members_may_post: true,
            members_may_post_pictures: false,
            max_picture_kb: fleetcomms_proto::DEFAULT_PICTURE_KB,
        }
    }

    #[test]
    fn saved_device_is_found_by_id_then_name() {
        let d = |id: &str, name: &str| crate::config::AudioDevice {
            id: id.into(),
            name: name.into(),
        };
        let list = vec![d("{a}", "Speakers"), d("{b}", "Headset")];
        // Same id, renamed: still that device.
        assert_eq!(find_device(&list, &d("{b}", "Old name")), Some(&list[1]));
        // New id (another USB port), same name.
        assert_eq!(find_device(&list, &d("{z}", "Headset")), Some(&list[1]));
        assert_eq!(find_device(&list, &d("{z}", "Gone")), None);
    }

    #[test]
    fn typing_offers_own_chats_first_and_replies() {
        let names = Names::from_rooms(vec![
            room(
                "announcements",
                ChatKind::Announcements,
                "Announcements",
                None,
                false,
            ),
            room("org", ChatKind::Org, "Org chat", None, true),
            room("c_ch1", ChatKind::Channel, "Op Night", Some("ch1"), true),
            room(
                "k_ch1",
                ChatKind::Command,
                "Op Night command",
                Some("ch1"),
                true,
            ),
            room(
                "g_gA",
                ChatKind::Group,
                "Op Night / Wing Alpha",
                Some("ch1"),
                true,
            ),
            room(
                "g_gB",
                ChatKind::Group,
                "Op Night / Mining",
                Some("ch1"),
                true,
            ),
            room("c_ch2", ChatKind::Channel, "Other op", Some("ch2"), true),
            room("d_1", ChatKind::Direct, "Ann", None, true),
        ]);
        let (t, sel) = typing_targets(&names, "ch1", Some("gA"), &[], false);
        let labels: Vec<&str> = t.iter().map(|(_, l)| l.as_str()).collect();
        assert_eq!(labels, ["GRP Wing Alpha", "CMD", "OP", "ORG"]);
        assert_eq!(sel, 0);
        let recent = vec!["d_1".to_string(), "g_gB".to_string(), "c_ch2".to_string()];
        let (t, sel) = typing_targets(&names, "ch1", Some("gA"), &recent, true);
        let labels: Vec<&str> = t.iter().map(|(_, l)| l.as_str()).collect();
        assert_eq!(
            labels,
            ["GRP Wing Alpha", "CMD", "OP", "DM Ann", "GRP Mining", "ORG"]
        );
        assert_eq!(t[sel].0, "d_1");
        let (_, sel) = typing_targets(&names, "ch1", None, &recent, false);
        assert_eq!(sel, 0);
    }
}
