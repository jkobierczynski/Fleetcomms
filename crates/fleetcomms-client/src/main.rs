//! Fleetcomms client, command-line stage: sign in with Discord or an invite
//! code, join a channel's nets with push-to-talk per net, and (for Fleet
//! command) run groups from the command line.

mod admin;
mod api;
mod app;
mod chat;
mod config;
mod e2ee;
mod events;
mod hotkey;
mod login;
mod panel;
mod ptt;
mod store;
mod update;
mod voice;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use fleetcomms_proto::{AppRole, GroupKind, Net};

fn parse_net(s: &str) -> Result<Net, String> {
    match s.to_ascii_lowercase().as_str() {
        "group" | "1" => Ok(Net::Primary),
        "command" | "2" => Ok(Net::Command),
        "broadcast" | "3" => Ok(Net::Broadcast),
        _ => Err("use group, command or broadcast".into()),
    }
}

#[derive(Parser)]
#[command(name = "fleetcomms", version, about = "Fleetcomms voice client")]
struct Cli {
    /// Without a command, the app window opens.
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Sign in with Discord.
    Login {
        /// Org server URL, e.g. https://comms.example.org
        #[arg(long, env = "FLEETCOMMS_SERVER")]
        server: String,
    },
    /// Sign in with an invite code (no Discord needed).
    Redeem {
        #[arg(long, env = "FLEETCOMMS_SERVER")]
        server: String,
        code: String,
        /// Name others will see.
        #[arg(long)]
        name: String,
    },
    /// Show who you are signed in as.
    Whoami,
    /// List channels and their groups.
    Channels,
    /// Join a channel's voice nets: "Channel/Group" joins or moves to that
    /// group; "Channel" rejoins the group you are in.
    Join {
        /// "Channel/Group", "Channel", or a group id.
        target: String,
        /// Also listen to this group (repeat for more), e.g. --monitor Mining.
        #[arg(long)]
        monitor: Vec<String>,
        /// Listen everywhere without transmitting.
        #[arg(long)]
        listen_only: bool,
        /// Use a terminal push-to-talk key instead of the saved bindings (a
        /// letter, digit, space, insert, pageup, f13...). It only works while
        /// this window has focus.
        #[arg(long)]
        ptt: Option<String>,
        /// Do not show the in-game overlay this time.
        #[arg(long)]
        no_overlay: bool,
    },
    /// Set the push-to-talk button: press any key, mouse button or joystick
    /// button. It then works while the game has focus.
    Bind {
        /// Which push-to-talk: group (PTT 1, default), command (PTT 2) or
        /// broadcast (PTT 3).
        #[arg(long, default_value = "group", value_parser = parse_net)]
        net: Net,
        /// Keep the current bindings and add this one (any of them talks).
        #[arg(long)]
        add: bool,
        /// Show the current bindings.
        #[arg(long, conflicts_with_all = ["add", "clear"])]
        show: bool,
        /// Remove all bindings (back to the terminal key).
        #[arg(long, conflicts_with = "add")]
        clear: bool,
    },
    /// Change the in-game overlay: position, translucency, on/off. Shows a
    /// preview for a few seconds so you can check it over the game.
    Overlay {
        /// Snap to a corner: top-left, top-right, bottom-left, bottom-right
        /// (clears an exact position).
        #[arg(long)]
        corner: Option<fleetcomms_overlay::Corner>,
        /// Exact position of the top-left corner in screen pixels (0,0 is the
        /// main screen's top-left). Give both --x and --y.
        #[arg(long, requires = "y", allow_hyphen_values = true)]
        x: Option<i32>,
        #[arg(long, requires = "x", allow_hyphen_values = true)]
        y: Option<i32>,
        /// 1.0 solid down to 0.2 very see-through.
        #[arg(long)]
        opacity: Option<f32>,
        /// Keep the overlay out of screenshots and streams.
        #[arg(long)]
        hide_from_capture: Option<bool>,
        /// Show the overlay while in a room.
        #[arg(long)]
        enabled: Option<bool>,
        /// Save without showing the preview.
        #[arg(long)]
        no_preview: bool,
    },
    /// Issue an invite code (Fleet command and Org admins).
    Invite {
        #[arg(long, default_value = "guest")]
        role: AppRole,
        #[arg(long, default_value_t = 48)]
        hours: u32,
    },
    /// Create a channel with groups (Org admins), e.g.
    /// `create-channel "Op Night" --command-net "Command net" "Wing Alpha"`.
    CreateChannel {
        name: String,
        groups: Vec<String>,
        /// Also create the channel's command net under this name.
        #[arg(long)]
        command_net: Option<String>,
    },
    /// Voice activation instead of push-to-talk, where the channel allows it:
    /// `voice-activation on --threshold -45`, `voice-activation --test` shows
    /// your microphone level so you can pick the threshold.
    VoiceActivation {
        state: Option<chat::OnOff>,
        /// Speech louder than this opens the mic, in dB (-96 silent to 0 loudest).
        #[arg(long, allow_hyphen_values = true)]
        threshold: Option<f32>,
        /// Show the microphone level for 15 seconds.
        #[arg(long)]
        test: bool,
    },
    /// Set yourself away (or `away off` to be back). Others see it in the
    /// overlay and the panel. In voice, press a in the terminal.
    Away { state: Option<chat::OnOff> },
    /// Channel rules (people who run the channel): `channel-settings "Op Night"
    /// --voice-activation on` allows voice activation; off means push-to-talk only.
    ChannelSettings {
        channel: String,
        #[arg(long)]
        voice_activation: Option<chat::OnOff>,
    },
    /// Chat: list rooms, read, send, follow, direct messages, ad-hoc groups.
    Chat {
        #[command(subcommand)]
        cmd: Option<chat::ChatCmd>,
    },
    /// Open the admin panel for a channel: drag people between groups.
    Panel { channel: String },
    /// Show a channel's groups and who is in them.
    Roster { channel: String },
    /// List accounts (not for guests).
    Users,
    /// Put someone in a group, or move them (people who run the channel).
    Assign {
        channel: String,
        user: String,
        group: String,
    },
    /// Take someone out of their group, or leave yourself (no user given).
    Unassign {
        channel: String,
        user: Option<String>,
    },
    /// Appoint a group lead (they get the command net).
    Lead {
        channel: String,
        user: String,
        #[arg(long)]
        remove: bool,
    },
    /// Let a Fleet command member run a channel (Org admins).
    Commander {
        channel: String,
        user: String,
        #[arg(long)]
        remove: bool,
    },
    /// Mute someone in a channel: they can only listen.
    Mute {
        channel: String,
        user: String,
        #[arg(long)]
        undo: bool,
    },
    /// Remove someone from a channel until they are assigned again.
    Kick {
        channel: String,
        user: String,
        /// Let them join on their own again.
        #[arg(long)]
        undo: bool,
    },
    /// Add a group to a channel.
    AddGroup {
        channel: String,
        name: String,
        /// Make it the channel's command net.
        #[arg(long)]
        command_net: bool,
        #[arg(long)]
        guests_may_talk: bool,
    },
    /// Change or dissolve a group: `group "Op Night/Mining" --lock`.
    Group {
        /// "Channel/Group" or a group id.
        target: String,
        /// Only people Fleet command assigns may be in it.
        #[arg(long, conflicts_with = "unlock")]
        lock: bool,
        #[arg(long)]
        unlock: bool,
        #[arg(long)]
        rename: Option<String>,
        /// Whether others in the channel may listen in.
        #[arg(long)]
        monitor_allowed: Option<bool>,
        #[arg(long)]
        guests_may_talk: Option<bool>,
        /// Remove the group; its members are unassigned.
        #[arg(long, conflicts_with_all = ["lock", "unlock", "rename", "monitor_allowed", "guests_may_talk"])]
        dissolve: bool,
    },
    /// Op templates: saved group layouts.
    Template {
        #[command(subcommand)]
        cmd: admin::TemplateCmd,
    },
    /// List microphones and headphones, or pick the ones voice uses:
    /// `devices --mic "USB" --headphones "Headset"` (part of the name is
    /// enough; "default" goes back to the Windows default).
    Devices {
        #[arg(long)]
        mic: Option<String>,
        #[arg(long)]
        headphones: Option<String>,
    },
    /// Update Fleetcomms to the newest signed release.
    Update {
        /// Only say whether there is one.
        #[arg(long)]
        check: bool,
    },
    /// Sign out and end this device's session on the server.
    Logout {
        /// Only forget the session on this PC (when the server is unreachable).
        #[arg(long)]
        local: bool,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            // WebRTC logs every unreachable network adapter as an error; keep that
            // out of the terminal unless asked for (RUST_LOG=libwebrtc=warn).
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "warn,libwebrtc=off".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    update::clean_up();
    let Some(cmd) = Cli::parse().cmd else {
        detach_console();
        return app::run().await;
    };
    match cmd {
        Cmd::Login { server } => {
            let u = login::discord(&server).await?;
            print_user(&u);
        }
        Cmd::Redeem { server, code, name } => {
            let u = login::invite(&server, &code, &name).await?;
            print_user(&u);
        }
        Cmd::Whoami => {
            let api = api::Api::resume().await?;
            println!("server: {}", api.server());
            print_user(&api.user().expect("resumed"));
        }
        Cmd::Channels => {
            let mut api = api::Api::resume().await?;
            let chans = api.channels().await?;
            if chans.is_empty() {
                println!("No channels yet.");
            }
            for c in &chans {
                admin::print_channel(c);
            }
        }
        Cmd::Join {
            target,
            monitor,
            listen_only,
            ptt,
            no_overlay,
        } => {
            let overlay = if no_overlay {
                None
            } else {
                config::Config::load()?.overlay.options()?
            };
            let mut api = api::Api::resume().await?;
            let (channel, join_group) = if target.starts_with("gr_") || target.contains('/') {
                let (c, g) = admin::find_channel_group(&mut api, &target).await?;
                (c, Some(g.id))
            } else {
                (admin::find_channel(&mut api, &target).await?, None)
            };
            let monitor = monitor
                .iter()
                .map(|m| admin::find_group(&channel, m).map(|g| g.id.clone()))
                .collect::<Result<Vec<_>>>()?;
            voice::join(
                &mut api,
                voice::JoinOptions {
                    channel_id: channel.id,
                    channel_name: channel.name,
                    join_group,
                    monitor,
                    listen_only,
                    ptt_key: ptt,
                    overlay,
                },
                voice::Host::Terminal,
            )
            .await?;
        }
        Cmd::Bind {
            net,
            add,
            show,
            clear,
        } => bind(net, add, show, clear).await?,
        Cmd::Overlay {
            corner,
            x,
            y,
            opacity,
            hide_from_capture,
            enabled,
            no_preview,
        } => {
            let mut cfg = config::Config::load()?;
            let o = &mut cfg.overlay;
            if let Some(c) = corner {
                o.corner = c.to_string();
                o.x = None;
                o.y = None;
            }
            if let (Some(x), Some(y)) = (x, y) {
                o.x = Some(x);
                o.y = Some(y);
            }
            if let Some(v) = opacity {
                o.opacity = v;
            }
            if let Some(v) = hide_from_capture {
                o.hide_from_capture = v;
            }
            if let Some(v) = enabled {
                o.enabled = v;
            }
            let opts = o.validated()?;
            cfg.save()?;
            let o = &cfg.overlay;
            match opts.at {
                Some((x, y)) => println!("Overlay at x={x}, y={y}"),
                None => println!("Overlay in the {} corner", opts.corner),
            }
            println!(
                "opacity {:.2}, {}, {}",
                opts.opacity,
                if o.hide_from_capture {
                    "hidden from capture"
                } else {
                    "visible in capture"
                },
                if o.enabled { "on" } else { "off" }
            );
            if !no_preview {
                preview(opts).await?;
            }
        }
        Cmd::Invite { role, hours } => {
            let mut api = api::Api::resume().await?;
            let inv = api.create_invite(role, hours).await?;
            println!("{}  ({}, valid {hours}h, single use)", inv.code, inv.role);
        }
        Cmd::CreateChannel {
            name,
            groups,
            command_net,
        } => {
            let mut api = api::Api::resume().await?;
            let ch = api.create_channel(&name).await?;
            println!("created channel {} ({})", ch.name, ch.id);
            let groups = command_net
                .map(|n| (n, GroupKind::Command))
                .into_iter()
                .chain(groups.into_iter().map(|n| (n, GroupKind::Squad)));
            for (g, kind) in groups {
                match api.create_group(&ch.id, &g, false, kind).await {
                    Ok(gr) => println!("  - {} ({})", gr.name, gr.id),
                    Err(e) => bail!(
                        "group \"{g}\" was not created: {e}. The channel and the groups above exist."
                    ),
                }
            }
        }
        Cmd::VoiceActivation {
            state,
            threshold,
            test,
        } => voice_activation(state, threshold, test).await?,
        Cmd::Away { state } => {
            let mut api = api::Api::resume().await?;
            let away = state.is_none_or(|s| s == chat::OnOff::On);
            api.set_away(away).await?;
            println!(
                "{}",
                if away {
                    "You are away. `fleetcomms away off` when you are back."
                } else {
                    "You are back."
                }
            );
        }
        Cmd::ChannelSettings {
            channel,
            voice_activation,
        } => {
            let mut api = api::Api::resume().await?;
            let ch = admin::find_channel(&mut api, &channel).await?;
            let ch = match voice_activation {
                Some(v) => {
                    api.update_channel(
                        &ch.id,
                        &fleetcomms_proto::UpdateChannelRequest {
                            voice_activation: Some(v == chat::OnOff::On),
                        },
                    )
                    .await?
                }
                None => ch,
            };
            println!(
                "{}: {}",
                ch.name,
                if ch.voice_activation {
                    "voice activation allowed"
                } else {
                    "push-to-talk only"
                }
            );
        }
        Cmd::Chat { cmd } => {
            let cmd = cmd.unwrap_or(chat::ChatCmd::Rooms { archived: false });
            // Hotkey, canned messages and speech are settings on this PC.
            if let Some(cmd) = chat::settings(cmd).await? {
                let mut api = api::Api::resume().await?;
                chat::run(&mut api, cmd).await?
            }
        }
        Cmd::Panel { channel } => {
            let mut api = api::Api::resume().await?;
            let ch = admin::find_channel(&mut api, &channel).await?;
            panel::run(api, ch.id, ch.name).await?
        }
        Cmd::Roster { channel } => admin::roster(&mut api::Api::resume().await?, &channel).await?,
        Cmd::Users => admin::users(&mut api::Api::resume().await?).await?,
        Cmd::Assign {
            channel,
            user,
            group,
        } => admin::assign(&mut api::Api::resume().await?, &channel, &user, &group).await?,
        Cmd::Unassign { channel, user } => {
            admin::unassign(&mut api::Api::resume().await?, &channel, user.as_deref()).await?
        }
        Cmd::Lead {
            channel,
            user,
            remove,
        } => {
            let mut api = api::Api::resume().await?;
            admin::flag(&mut api, "leads", &channel, &user, !remove).await?
        }
        Cmd::Commander {
            channel,
            user,
            remove,
        } => {
            let mut api = api::Api::resume().await?;
            admin::flag(&mut api, "commanders", &channel, &user, !remove).await?
        }
        Cmd::Mute {
            channel,
            user,
            undo,
        } => {
            let mut api = api::Api::resume().await?;
            admin::flag(&mut api, "mute", &channel, &user, !undo).await?
        }
        Cmd::Kick {
            channel,
            user,
            undo,
        } => {
            let mut api = api::Api::resume().await?;
            admin::flag(&mut api, "kick", &channel, &user, !undo).await?
        }
        Cmd::AddGroup {
            channel,
            name,
            command_net,
            guests_may_talk,
        } => {
            let mut api = api::Api::resume().await?;
            admin::add_group(&mut api, &channel, &name, command_net, guests_may_talk).await?
        }
        Cmd::Group {
            target,
            lock,
            unlock,
            rename,
            monitor_allowed,
            guests_may_talk,
            dissolve,
        } => {
            let mut api = api::Api::resume().await?;
            admin::group(
                &mut api,
                &target,
                admin::GroupChange {
                    lock,
                    unlock,
                    rename,
                    monitor_allowed,
                    guests_may_talk,
                    dissolve,
                },
            )
            .await?
        }
        Cmd::Devices { mic, headphones } => devices(mic, headphones)?,
        Cmd::Update { check } => match update::check().await? {
            None => println!("Fleetcomms {} is the newest version.", update::CURRENT),
            Some(m) if check => println!(
                "Fleetcomms {} is out (you have {}). `fleetcomms update` installs it.",
                m.version,
                update::CURRENT
            ),
            Some(m) => {
                println!("Downloading Fleetcomms {}...", m.version);
                update::install(&m).await?;
                println!(
                    "Updated to {}: its signature and contents were checked. Start Fleetcomms again to use it.",
                    m.version
                );
            }
        },
        Cmd::Template { cmd } => admin::template(&mut api::Api::resume().await?, cmd).await?,
        Cmd::Logout { local } => {
            if local {
                store::clear_session()?;
                println!(
                    "Forgot the session on this PC. It stays valid on the server until it expires."
                );
                return Ok(());
            }
            let ended = match api::Api::resume().await {
                Ok(mut api) => api.logout().await,
                // resume() deletes the saved session when the server rejects its refresh
                // token. That proves this device can no longer use it, not that the
                // server ended it (a rotated token may have been lost in transit).
                Err(_) if store::load_session()?.is_none() => Ok(false),
                Err(e) => Err(e),
            };
            match ended {
                Ok(true) => println!("Signed out. This device's session has ended on the server."),
                Ok(false) => println!(
                    "Signed out on this PC. The server did not confirm that this device's session \
                     ended, and this PC can no longer use it. Any server-side remainder expires when \
                     its refresh token does (set by the server's refresh_token_ttl_days)."
                ),
                Err(e) => bail!(
                    "could not end the session on the server: {e}\n\
                     Your session is still saved. Run `fleetcomms logout` again when the server is reachable, \
                     or `fleetcomms logout --local` to only forget it on this PC."
                ),
            }
        }
    }
    Ok(())
}

async fn voice_activation(
    state: Option<chat::OnOff>,
    threshold: Option<f32>,
    test: bool,
) -> Result<()> {
    let mut cfg = config::Config::load()?;
    if let Some(s) = state {
        cfg.voice.activation = s == chat::OnOff::On;
    }
    if let Some(t) = threshold {
        if !(-90.0..=0.0).contains(&t) {
            bail!("the threshold is between -90 and 0 dB");
        }
        cfg.voice.threshold_db = t;
    }
    cfg.save()?;
    println!(
        "Voice activation {} (threshold {:.0} dB). Channels allow it or require push-to-talk;          push-to-talk always works too.",
        if cfg.voice.activation { "on" } else { "off" },
        cfg.voice.threshold_db
    );
    if test {
        let threshold = cfg.voice.threshold_db;
        println!("Speak normally, then stay quiet. Showing your level for 15 seconds...");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<f32>();
        let mic = cfg.audio.microphone.as_ref().map(|d| d.name.as_str());
        let meter = fleetcomms_input::mic_levels(mic, move |db| {
            let _ = tx.send(db);
        })?;
        let end = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
        let mut tick = tokio::time::interval(std::time::Duration::from_millis(200));
        let mut peak = fleetcomms_input::FLOOR_DB;
        loop {
            tokio::select! {
                Some(db) = rx.recv() => peak = peak.max(db),
                _ = tick.tick() => {
                    let bar = ((peak + 70.0).clamp(0.0, 70.0) / 2.0) as usize;
                    let mark = ((threshold + 70.0).clamp(0.0, 70.0) / 2.0) as usize;
                    let line: String = (0..36)
                        .map(|i| if i == mark { '|' } else if i < bar { '#' } else { ' ' })
                        .collect();
                    println!("{peak:>6.1} dB [{line}] {}", if peak >= threshold { "talk" } else { "" });
                    peak = fleetcomms_input::FLOOR_DB;
                    if tokio::time::Instant::now() >= end {
                        break;
                    }
                }
            }
        }
        drop(meter);
        println!(
            "| marks the threshold. Pick one between your quiet level and your speaking level:              `fleetcomms voice-activation --threshold -40`."
        );
    }
    Ok(())
}

/// Started by a double-click, the program got a console window of its own;
/// the app does not need it, so close it. Started from a terminal, the
/// terminal stays as it is (and keeps any log lines).
fn detach_console() {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Console::{FreeConsole, GetConsoleProcessList};
        let mut ids = [0u32; 2];
        // SAFETY: the buffer is valid for two process ids.
        let n = unsafe { GetConsoleProcessList(ids.as_mut_ptr(), ids.len() as u32) };
        if n == 1 {
            // SAFETY: no handles to the console are held here.
            unsafe { FreeConsole() };
        }
    }
}

fn devices(mic: Option<String>, headphones: Option<String>) -> Result<()> {
    let list = voice::audio_devices()?;
    let mut cfg = config::Config::load()?;
    let pick = |kind: &str,
                want: &str,
                all: &[config::AudioDevice]|
     -> Result<Option<config::AudioDevice>> {
        if want.eq_ignore_ascii_case("default") {
            return Ok(None);
        }
        let w = want.to_lowercase();
        let hits: Vec<&config::AudioDevice> = all
            .iter()
            .filter(|d| d.name.to_lowercase().contains(&w))
            .collect();
        match hits.as_slice() {
            [one] => Ok(Some((*one).clone())),
            [] => bail!("no {kind} named like \"{want}\": run `fleetcomms devices` for the list"),
            _ => bail!("\"{want}\" matches several {kind}s; give more of the name"),
        }
    };
    let changed = mic.is_some() || headphones.is_some();
    if let Some(m) = mic {
        cfg.audio.microphone = pick("microphone", &m, &list.microphones)?;
    }
    if let Some(h) = headphones {
        cfg.audio.headphones = pick("headphone", &h, &list.headphones)?;
    }
    if changed {
        cfg.save()?;
    }
    let show = |title: &str, all: &[config::AudioDevice], saved: &Option<config::AudioDevice>| {
        println!("{title}:");
        let chosen = saved.as_ref().and_then(|s| voice::find_device(all, s));
        for d in all {
            let mark = if chosen == Some(d) { "*" } else { " " };
            println!(" {mark} {}", d.name);
        }
        match (saved, chosen) {
            (None, _) => println!("   (using the Windows default)"),
            (Some(s), None) => println!(
                "   ({} is not plugged in: using the Windows default)",
                s.name
            ),
            _ => {}
        }
    };
    show("Microphones", &list.microphones, &cfg.audio.microphone);
    show(
        "Headphones and speakers",
        &list.headphones,
        &cfg.audio.headphones,
    );
    if changed {
        println!("Saved. Voice uses them from the next join.");
    }
    Ok(())
}

/// Show the overlay with sample names for a few seconds.
async fn preview(opts: fleetcomms_overlay::Options) -> Result<()> {
    let ov = fleetcomms_overlay::Overlay::start(opts)?;
    let row = |name: &str, speaking: bool, is_me: bool| fleetcomms_overlay::Row {
        name: name.into(),
        speaking,
        is_me,
        away: false,
    };
    ov.show(fleetcomms_overlay::View {
        chat: vec![fleetcomms_overlay::ChatLine {
            tag: "GRP".into(),
            from: "Lead".into(),
            text: "Form up on me, heading to Yela".into(),
        }],
        title: "Preview/Wing Alpha".into(),
        rows: vec![
            row("You", false, true),
            row("Wingman", true, false),
            row("Lead", false, false),
        ],
    });
    println!("Showing a preview for 8 seconds...");
    tokio::time::sleep(std::time::Duration::from_secs(8)).await;
    drop(ov);
    Ok(())
}

async fn bind(net: Net, add: bool, show: bool, clear: bool) -> Result<()> {
    let mut cfg = config::Config::load()?;
    if show {
        let all = cfg.all_bindings()?;
        if all.is_empty() {
            println!("No push-to-talk bindings. Run `fleetcomms bind` to set one.");
        }
        for (n, b) in &all {
            println!("{:<9} {}  ({b})", n.to_string(), b.describe());
        }
        return Ok(());
    }
    if clear {
        cfg.set_bindings_for(net, &[]);
        cfg.save()?;
        match net {
            Net::Primary => {
                println!("Group push-to-talk removed. `join` uses the terminal key again.")
            }
            _ => println!("Push-to-talk for the {net} net removed."),
        }
        return Ok(());
    }
    println!(
        "Press the key, mouse button (middle, 4 or 5) or joystick button you want for push-to-talk on the {net} net.\n\
         It is detected even while another window has focus. Esc cancels."
    );
    let got = tokio::task::spawn_blocking(|| {
        fleetcomms_input::capture(std::time::Duration::from_secs(60))
    })
    .await??;
    let b = match got {
        fleetcomms_input::Captured::Cancelled => {
            println!("Cancelled. Nothing changed.");
            return Ok(());
        }
        fleetcomms_input::Captured::Pressed(b) => b,
    };
    for line in save_binding(&mut cfg, net, b, add)? {
        println!("{line}");
    }
    Ok(())
}

/// Save a push-to-talk button for a net, replacing its others unless `add`.
/// Returns what changed, as lines for the user.
fn save_binding(
    cfg: &mut config::Config,
    net: Net,
    b: fleetcomms_input::Binding,
    add: bool,
) -> Result<Vec<String>> {
    let mut bindings = cfg.bindings_for(net)?;
    if !add {
        bindings.clear();
    }
    if !bindings.contains(&b) {
        bindings.push(b);
    }
    // One button does one thing.
    let mut lines = cfg.release(b, Some(net))?;
    cfg.set_bindings_for(net, &bindings);
    cfg.save()?;
    let names: Vec<String> = bindings.iter().map(|b| b.describe()).collect();
    lines.push(format!(
        "Push-to-talk on the {net} net: {}",
        names.join(" or ")
    ));
    Ok(lines)
}

fn print_user(u: &fleetcomms_proto::UserInfo) {
    println!("Signed in as {} ({}, {})", u.display_name, u.role, u.id);
    if let Some(fp) = &u.key_fingerprint {
        println!("Device key fingerprint: {fp}");
    }
}
