//! Fleetcomms client, command-line stage (build step 1 and 2 of the design):
//! sign in with Discord or an invite code, list channels, and join a group's
//! voice room with push-to-talk.

mod api;
mod config;
mod login;
mod ptt;
mod store;
mod voice;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use fleetcomms_proto::AppRole;

#[derive(Parser)]
#[command(name = "fleetcomms", version, about = "Fleetcomms voice client")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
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
    /// Join a group's voice room.
    Join {
        /// Group id (see `fleetcomms channels`), or "Channel/Group" by name.
        group: String,
        /// Monitor without transmitting.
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
    /// Create a channel with groups (Org admins), e.g. `create-channel "Op Night" "Command net" "Wing Alpha"`.
    CreateChannel { name: String, groups: Vec<String> },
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

    match Cli::parse().cmd {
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
            print_user(api.user().expect("resumed"));
        }
        Cmd::Channels => {
            let mut api = api::Api::resume().await?;
            let chans = api.channels().await?;
            if chans.is_empty() {
                println!("No channels yet.");
            }
            for c in chans {
                println!("{}  ({})", c.name, c.id);
                for g in c.groups {
                    let guests = if g.guests_may_talk {
                        "  [guests may talk]"
                    } else {
                        ""
                    };
                    println!("  - {}  ({}){guests}", g.name, g.id);
                }
            }
        }
        Cmd::Join {
            group,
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
            let group_id = resolve_group(&mut api, &group).await?;
            voice::join(
                &mut api,
                voice::JoinOptions {
                    group_id,
                    listen_only,
                    ptt_key: ptt,
                    title: group,
                    overlay,
                },
            )
            .await?;
        }
        Cmd::Bind { add, show, clear } => bind(add, show, clear).await?,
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
        Cmd::CreateChannel { name, groups } => {
            let mut api = api::Api::resume().await?;
            let ch = api.create_channel(&name).await?;
            println!("created channel {} ({})", ch.name, ch.id);
            for g in groups {
                match api.create_group(&ch.id, &g, false).await {
                    Ok(gr) => println!("  - {} ({})", gr.name, gr.id),
                    Err(e) => bail!(
                        "group \"{g}\" was not created: {e}. The channel and the groups above exist."
                    ),
                }
            }
        }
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

/// Show the overlay with sample names for a few seconds.
async fn preview(opts: fleetcomms_overlay::Options) -> Result<()> {
    let ov = fleetcomms_overlay::Overlay::start(opts)?;
    let row = |name: &str, speaking: bool, is_me: bool| fleetcomms_overlay::Row {
        name: name.into(),
        speaking,
        is_me,
    };
    ov.show(fleetcomms_overlay::View {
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

async fn bind(add: bool, show: bool, clear: bool) -> Result<()> {
    let mut cfg = config::Config::load()?;
    let mut bindings = cfg.bindings()?;
    if show {
        if bindings.is_empty() {
            println!("No push-to-talk bindings. Run `fleetcomms bind` to set one.");
        }
        for b in &bindings {
            println!("{}  ({b})", b.describe());
        }
        return Ok(());
    }
    if clear {
        cfg.set_bindings(&[]);
        cfg.save()?;
        println!("Push-to-talk bindings removed. `join` uses the terminal key again.");
        return Ok(());
    }
    println!(
        "Press the key, mouse button (middle, 4 or 5) or joystick button you want for push-to-talk.\n\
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
    if !add {
        bindings.clear();
    }
    if !bindings.contains(&b) {
        bindings.push(b);
    }
    cfg.set_bindings(&bindings);
    cfg.save()?;
    let names: Vec<String> = bindings.iter().map(|b| b.describe()).collect();
    println!("Push-to-talk: {}", names.join(" or "));
    Ok(())
}

fn print_user(u: &fleetcomms_proto::UserInfo) {
    println!("Signed in as {} ({}, {})", u.display_name, u.role, u.id);
    if let Some(fp) = &u.key_fingerprint {
        println!("Device key fingerprint: {fp}");
    }
}

/// Accept a group id or "Channel/Group" by name (case-insensitive).
async fn resolve_group(api: &mut api::Api, input: &str) -> Result<String> {
    if input.starts_with("gr_") {
        return Ok(input.to_string());
    }
    let Some((ch, gr)) = input.split_once('/') else {
        bail!("give a group id (gr_...) or \"Channel/Group\"");
    };
    for c in api.channels().await? {
        if c.name.eq_ignore_ascii_case(ch.trim())
            && let Some(g) = c
                .groups
                .iter()
                .find(|g| g.name.eq_ignore_ascii_case(gr.trim()))
        {
            return Ok(g.id.clone());
        }
    }
    bail!("no group \"{input}\"; see `fleetcomms channels`")
}
