//! Joining a group's voice room with push-to-talk.

use crate::api::Api;
use crate::ptt::{self, Input, Mode};
use anyhow::{Context, Result};
use fleetcomms_proto::VoiceAccess;
use livekit::prelude::*;
use std::collections::BTreeMap;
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
    pub ptt_key: String,
}

pub async fn join(api: &mut Api, opts: JoinOptions) -> Result<()> {
    let key = ptt::parse_key(&opts.ptt_key)?;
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

    let mut roster: BTreeMap<String, String> = room
        .remote_participants()
        .values()
        .map(|p| (p.identity().to_string(), p.name().to_string()))
        .collect();
    print_roster(&roster);

    let (tx, mut inputs) = mpsc::unbounded_channel();
    let reader = ptt::spawn(key, tx)?;
    let leave = ptt::leave_key(key);
    let mode = reader.mode;
    if mic.is_some() {
        match mode {
            Mode::Hold => say!("Hold [{}] to talk. Press {leave} to leave.", opts.ptt_key),
            Mode::Toggle => say!(
                "Press [{}] to start and stop talking (this terminal cannot report key releases). Press {leave} to leave.",
                opts.ptt_key
            ),
        }
    } else {
        say!("Press {leave} to leave.");
    }

    loop {
        tokio::select! {
            input = inputs.recv() => match input {
                Some(Input::TalkStart) => if let Some(m) = &mic { m.unmute(); say!("[TX] transmitting"); },
                Some(Input::TalkStop) => if let Some(m) = &mic { m.mute(); say!("[--] stopped"); },
                Some(Input::Quit) | None => break,
            },
            ev = events.recv() => match ev {
                Some(RoomEvent::ParticipantConnected(p)) => {
                    say!("+ {} joined", p.name());
                    roster.insert(p.identity().to_string(), p.name().to_string());
                }
                Some(RoomEvent::ParticipantDisconnected(p)) => {
                    say!("- {} left", p.name());
                    roster.remove(&p.identity().to_string());
                }
                Some(RoomEvent::ActiveSpeakersChanged { speakers }) => {
                    let names: Vec<String> = speakers.iter().map(|p| p.name().to_string()).collect();
                    if !names.is_empty() {
                        say!("speaking: {}", names.join(", "));
                    }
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

    // Stop the key reader and restore the terminal before anything else prints.
    drop(reader);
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
