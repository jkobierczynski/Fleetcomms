//! The membership bot: watches the org's Discord server for members leaving,
//! being banned or losing roles, and removes their access straight away.
//!
//! Needs the privileged "Server Members Intent" enabled on the bot in the
//! Discord developer portal. Without the bot, a departed member keeps access
//! until their refresh is next checked.

use crate::{AppState, db};
use serenity::all::{
    Client, Context, EventHandler, GatewayIntents, GuildId, GuildMemberUpdateEvent, Member, Ready,
    User,
};
use serenity::async_trait;

/// Revoke every session of a user, disable the account, and kick them from
/// all LiveKit rooms. Used by the bot and by refresh-time re-checks.
pub async fn remove_access(s: &AppState, user_id: &str, reason: &str) {
    if let Err(e) = db::disable_user(&s.db, user_id).await {
        tracing::error!(error = %e, user_id, "failed to disable user");
    }
    db::audit(
        &s.db,
        "discord-bot",
        "access_removed",
        &format!("{user_id}: {reason}"),
    )
    .await;
    s.voice.kick_everywhere(user_id).await;
    tracing::info!(user_id, reason, "access removed");
}

struct Handler {
    state: AppState,
    guild: GuildId,
}

impl Handler {
    async fn removed(&self, user: &User, reason: &str) {
        if let Ok(Some(u)) = db::get_user_by_discord(&self.state.db, &user.id.to_string()).await
            && !u.disabled
        {
            remove_access(&self.state, &u.id, reason).await;
        }
    }
}

#[async_trait]
impl EventHandler for Handler {
    async fn ready(&self, _ctx: Context, ready: Ready) {
        tracing::info!(bot = %ready.user.name, "membership bot connected");
    }

    async fn guild_member_removal(
        &self,
        _ctx: Context,
        guild_id: GuildId,
        user: User,
        _m: Option<Member>,
    ) {
        if guild_id == self.guild {
            self.removed(&user, "left the Discord server").await;
        }
    }

    async fn guild_ban_addition(&self, _ctx: Context, guild_id: GuildId, user: User) {
        if guild_id == self.guild {
            self.removed(&user, "banned from the Discord server").await;
        }
    }

    async fn guild_member_update(
        &self,
        _ctx: Context,
        _old: Option<Member>,
        _new: Option<Member>,
        event: GuildMemberUpdateEvent,
    ) {
        if event.guild_id != self.guild {
            return;
        }
        let s = &self.state;
        let Ok(Some(user)) = db::get_user_by_discord(&s.db, &event.user.id.to_string()).await
        else {
            return; // never signed in to Fleetcomms
        };
        if user.disabled {
            return;
        }
        let roles: Vec<String> = event.roles.iter().map(|r| r.to_string()).collect();
        match s.discord.config().map_roles(&roles) {
            None => remove_access(s, &user.id, "lost all mapped roles").await,
            Some(role) if role < user.role => {
                // Demotion: apply now, end sessions so tokens with the old role stop working,
                // and drop them from rooms. They sign in again with the lower role.
                let _ = db::set_user_role(&s.db, &user.id, role, None).await;
                let _ = db::revoke_user_sessions(&s.db, &user.id).await;
                db::audit(
                    &s.db,
                    "discord-bot",
                    "role_demoted",
                    &format!("{}: {} -> {role}", user.id, user.role),
                )
                .await;
                s.voice.kick_everywhere(&user.id).await;
            }
            Some(role) if role > user.role => {
                // Promotion: record it; it takes effect at the next token refresh.
                let _ = db::set_user_role(&s.db, &user.id, role, None).await;
                db::audit(
                    &s.db,
                    "discord-bot",
                    "role_promoted",
                    &format!("{}: {} -> {role}", user.id, user.role),
                )
                .await;
            }
            Some(_) => {}
        }
    }
}

/// Run the bot until it fails. Reconnects are handled inside serenity.
pub async fn run(state: AppState) -> anyhow::Result<()> {
    let token = state.discord.config().bot_token.clone();
    let guild: u64 = state.discord.config().guild_id.parse()?;
    let intents =
        GatewayIntents::GUILDS | GatewayIntents::GUILD_MEMBERS | GatewayIntents::GUILD_MODERATION;
    let mut client = Client::builder(&token, intents)
        .event_handler(Handler {
            state,
            guild: GuildId::new(guild),
        })
        .await?;
    client.start().await?;
    Ok(())
}
