use anyhow::Result;
use clap::{Parser, Subcommand};
use fleetcomms_proto::{AppRole, GroupKind, TemplateGroup};
use fleetcomms_server::{AppState, bot, config::Config, db, routes};
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "fleetcomms-server", version, about = "Fleetcomms org server")]
struct Cli {
    /// Path to the TOML config file.
    #[arg(
        short,
        long,
        env = "FLEETCOMMS_CONFIG",
        default_value = "fleetcomms.toml"
    )]
    config: PathBuf,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the server (default).
    Serve,
    /// Issue an invite code from the command line, e.g. for break-glass Org admin accounts.
    Invite {
        #[arg(long, default_value = "guest")]
        role: AppRole,
        #[arg(long, default_value_t = 48)]
        hours: u32,
    },
    /// Create a channel with groups, e.g.
    /// `channel "Op Night" --command-net "Command net" "Wing Alpha" "Wing Bravo"`.
    Channel {
        name: String,
        groups: Vec<String>,
        /// Also create the channel's command net under this name.
        #[arg(long)]
        command_net: Option<String>,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,fleetcomms_server=debug,serenity=warn".into()),
        )
        .init();

    let cli = Cli::parse();
    let cfg = Config::load(&cli.config)?;
    let state = AppState::new(cfg).await?;

    match cli.cmd.unwrap_or(Cmd::Serve) {
        Cmd::Invite { role, hours } => {
            let (code, _) = db::create_invite(&state.db, role, "cli", hours).await?;
            db::audit(
                &state.db,
                "cli",
                "invite_issued",
                &format!("{role} for {hours}h"),
            )
            .await;
            println!("{code}  ({role}, valid {hours}h, single use)");
        }
        Cmd::Channel {
            name,
            groups,
            command_net,
        } => {
            let groups: Vec<TemplateGroup> = command_net
                .map(|name| TemplateGroup {
                    name,
                    kind: GroupKind::Command,
                })
                .into_iter()
                .chain(groups.into_iter().map(|name| TemplateGroup {
                    name,
                    kind: GroupKind::Squad,
                }))
                .collect();
            let ch = db::create_channel_with_groups(&state.db, &name, &groups).await?;
            db::audit(&state.db, "cli", "channel_created", &name).await;
            println!("created channel {} ({})", ch.name, ch.id);
        }
        Cmd::Serve => serve(state).await?,
    }
    Ok(())
}

async fn serve(state: AppState) -> Result<()> {
    // Chat retention (messages past each room's limit) and groups of rooms that are gone, hourly.
    {
        let db = state.db.clone();
        tokio::spawn(async move {
            let mut every = tokio::time::interval(std::time::Duration::from_secs(3600));
            loop {
                every.tick().await;
                match fleetcomms_server::chat::apply_retention(&db).await {
                    Ok(0) => {}
                    Ok(n) => tracing::info!(deleted = n, "chat retention"),
                    Err(e) => tracing::warn!(error = %e, "chat retention failed"),
                }
                if let Err(e) = fleetcomms_server::mls::prune(&db).await {
                    tracing::warn!(error = %e, "dropping old encryption groups failed");
                }
            }
        });
    }
    if state.discord.has_bot() {
        let s = state.clone();
        tokio::spawn(async move {
            // Keep retrying: an outage must not take the API down with it.
            loop {
                if let Err(e) = bot::run(s.clone()).await {
                    tracing::error!(error = %e, "membership bot stopped; retrying in 30s");
                }
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            }
        });
    } else {
        tracing::warn!(
            "no Discord bot token: departures and role changes in Discord are not detected, \
             and refreshes keep working on the role seen at login"
        );
    }

    // Request logs name the path only: query strings carry one-time sign-in
    // codes and OAuth state.
    let app = routes::router(state.clone()).layer(
        tower_http::trace::TraceLayer::new_for_http().make_span_with(
            |req: &axum::http::Request<axum::body::Body>| {
                tracing::debug_span!("request", method = %req.method(), path = %req.uri().path())
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind(&state.cfg.bind).await?;
    tracing::info!(
        guild = %state.cfg.discord.guild_id,
        mapped_roles = state.cfg.discord.roles.len(),
        unmapped_role = ?state.cfg.discord.unmapped_role,
        "Discord role mapping loaded"
    );
    tracing::info!(addr = %state.cfg.bind, "listening");
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown())
    .await?;
    Ok(())
}

async fn shutdown() {
    let _ = tokio::signal::ctrl_c().await;
}
