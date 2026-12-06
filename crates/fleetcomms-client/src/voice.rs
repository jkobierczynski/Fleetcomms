//! Joining a group's voice room with push-to-talk.

use crate::api::Api;
use crate::ptt::{self, Input, Mode};
use anyhow::{Context, Result};
use fleetcomms_proto::VoiceAccess;
use livekit::prelude::*;
use std::collections::{BTreeMap, HashSet};
use tokio::sync::mpsc;

/// Print a line that also works while the terminal is in raw mode.
macro_rules! say {
    ($($arg:tt)*) => {{
        print!("{}\r\n", format!($($arg)*));
        let _ = std::io::Write::flush(&mut std::io::stdout());
    }};
}

pub struct JoinOptions {
    pub group_id: String,
    pub listen_only: bool,
    /// A terminal PTT key. When unset, the bindings from `fleetcomms bind`
    /// are used, falling back to Space in the terminal.
    pub ptt_key: Option<String>,
    /// Shown as the overlay's title, e.g. "Op Night/Wing Alpha".
    pub title: String,
    /// In-game overlay settings; `None` turns it off.
    pub overlay: Option<fleetcomms_overlay::Options>,
}

/// Who is in the room and who is talking, for the overlay.
struct Live {
    me: String,
    transmitting: bool,
    /// identity -> display name of the others.
    roster: BTreeMap<String, String>,
    /// identities of the others currently speaking.
    speaking: HashSet<String>,
}

impl Live {
    fn view(&self, title: &str) -> fleetcomms_overlay::View {
        let mut rows = vec![fleetcomms_overlay::Row {
            name: self.me.clone(),
            speaking: self.transmitting,
            is_me: true,
        }];
        let mut others: Vec<(&String, &String)> = self.roster.iter().collect();
        others.sort_by_key(|(_, name)| name.to_lowercase());
        rows.extend(
            others
                .into_iter()
                .map(|(id, name)| fleetcomms_overlay::Row {
                    name: name.clone(),
                    speaking: self.speaking.contains(id),
                    is_me: false,
                }),
        );
        fleetcomms_overlay::View {
            title: title.to_string(),
            rows,
        }
    }
}

pub async fn join(api: &mut Api, opts: JoinOptions) -> Result<()> {
    let global = match &opts.ptt_key {
        Some(_) => Vec::new(),
        None => crate::config::Config::load()?.bindings()?,
    };
    let term_key_name = opts.ptt_key.clone().unwrap_or_else(|| "space".into());
    let term_key = if global.is_empty() {
        Some(ptt::parse_key(&term_key_name)?)
    } else {
        None
    };
    let vt = api.voice_token(&opts.group_id, opts.listen_only).await?;
    let me = api.user().cloned().context("no user")?;

    // Platform audio: the microphone and speakers through WebRTC's audio device
    // module (WASAPI on Windows) with echo cancellation, noise suppression and
    // gain control. Remote voices play out automatically.
    let audio = PlatformAudio::new().map_err(|e| anyhow::anyhow!("audio devices: {e}"))?;
    let _ = audio.set_echo_cancellation(true, true);
    let _ = audio.set_noise_suppression(true, true);
    let _ = audio.set_auto_gain_control(true, true);

    let (room, mut events) = Room::connect(&vt.url, &vt.token, RoomOptions::default())
        .await
        .context("connecting to the voice server")?;
    say!("Joined {} as {} ({}).", vt.room, me.display_name, me.role);

    let mic = if vt.access == VoiceAccess::Talk {
        let track = LocalAudioTrack::create_audio_track("microphone", audio.rtc_source());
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
        track.mute(); // Silent until PTT is pressed.
        Some(track)
    } else {
        say!("Listen-only in this group.");
        None
    };

    let mut live = Live {
        me: me.display_name.clone(),
        transmitting: false,
        roster: room
            .remote_participants()
            .values()
            .map(|p| (p.identity().to_string(), p.name().to_string()))
            .collect(),
        speaking: HashSet::new(),
    };
    print_roster(&live.roster);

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
    let refresh = |live: &Live| {
        if let Some(ov) = &overlay {
            ov.show(live.view(&opts.title));
        }
    };
    refresh(&live);

    let (tx, mut inputs) = mpsc::unbounded_channel();
    let listener = if mic.is_some() && !global.is_empty() {
        Some(ptt::spawn_global(global.clone(), tx.clone())?)
    } else {
        None
    };
    let reader = ptt::spawn(term_key, tx)?;
    let leave = ptt::leave_key(term_key);
    if mic.is_none() {
        say!("Press {leave} to leave.");
    } else if listener.is_some() {
        let names: Vec<String> = global.iter().map(|b| b.describe()).collect();
        say!(
            "Hold [{}] to talk, also while the game has focus. Press {leave} in this window to leave.",
            names.join(" or ")
        );
    } else {
        match reader.mode {
            Mode::Hold => say!("Hold [{term_key_name}] to talk. Press {leave} to leave."),
            Mode::Toggle => say!(
                "Press [{term_key_name}] to start and stop talking (this terminal cannot report key releases). Press {leave} to leave."
            ),
        }
        if cfg!(windows) {
            say!(
                "This key only works while this window has focus. Run `fleetcomms bind` for a button that works in-game."
            );
        }
    }

    loop {
        tokio::select! {
            input = inputs.recv() => match input {
                Some(Input::TalkStart) => if let Some(m) = &mic {
                    m.unmute();
                    say!("[TX] transmitting");
                    live.transmitting = true;
                    refresh(&live);
                },
                Some(Input::TalkStop) => if let Some(m) = &mic {
                    m.mute();
                    say!("[--] stopped");
                    live.transmitting = false;
                    refresh(&live);
                },
                Some(Input::Quit) | None => break,
            },
            ev = events.recv() => match ev {
                Some(RoomEvent::ParticipantConnected(p)) => {
                    say!("+ {} joined", p.name());
                    live.roster.insert(p.identity().to_string(), p.name().to_string());
                    refresh(&live);
                }
                Some(RoomEvent::ParticipantDisconnected(p)) => {
                    say!("- {} left", p.name());
                    let id = p.identity().to_string();
                    live.roster.remove(&id);
                    live.speaking.remove(&id);
                    refresh(&live);
                }
                Some(RoomEvent::ActiveSpeakersChanged { speakers }) => {
                    let names: Vec<String> = speakers.iter().map(|p| p.name().to_string()).collect();
                    if !names.is_empty() {
                        say!("speaking: {}", names.join(", "));
                    }
                    // Our own row follows push-to-talk, which reacts faster.
                    live.speaking = speakers
                        .iter()
                        .map(|p| p.identity().to_string())
                        .filter(|id| live.roster.contains_key(id))
                        .collect();
                    refresh(&live);
                }
                Some(RoomEvent::Reconnecting) => say!("connection lost, reconnecting..."),
                Some(RoomEvent::Reconnected) => say!("reconnected"),
                Some(RoomEvent::Disconnected { reason }) => {
                    say!("disconnected by the server ({reason:?})");
                    break;
                }
                None => break,
                _ => {}
            },
        }
    }

    // Stop the input threads and restore the terminal before anything else prints.
    drop(listener);
    drop(reader);
    drop(overlay);
    let _ = room.close().await;
    drop(audio);
    say!("Left the room.");
    Ok(())
}

fn print_roster(roster: &BTreeMap<String, String>) {
    if roster.is_empty() {
        say!("Nobody else is here yet.");
    } else {
        let names: Vec<&str> = roster.values().map(String::as_str).collect();
        say!("In the room: {}", names.join(", "));
    }
}
