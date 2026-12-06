//! The membership bot: watches the org's Discord server and keeps Fleetcomms
//! access in line with it.
//!
//! Every member event (leave, ban, role change) triggers a fresh lookup of that
//! member through the Discord API, serialized per user, rather than trusting the
//! event payload. Events can be handled out of order, but the last lookup always
//! sees Discord's current state. After a fresh gateway connection, when Discord
//! does not replay what was missed, every active account is reconciled.
//!
//! Needs the privileged "Server Members Intent" enabled on the bot in the
//! Discord developer portal.

use crate::discord::Membership;
use crate::{AppState, db};
use serenity::all::{
    Client, Context, EventHandler, GatewayIntents, GuildId, GuildMemberUpdateEvent, Member, Ready,
    User,
};
use serenity::async_trait;

/// Disable the account, end every session, and remove the user from all voice
/// rooms. The room removal runs even if the database write fails; the audit
/// entry is written only once access is actually removed.
pub async fn remove_access(s: &AppState, user_id: &str, reason: &str) -> anyhow::Result<()> {
    let voice = s.voice.clone();
    let uid = user_id.to_string();
    tokio::spawn(async move { voice.kick_everywhere(&uid).await });
    // Retry the database write a few times before reporting failure: a busy
    // SQLite file should not leave a departed member with access.
    let mut delay = std::time::Duration::from_millis(200);
    let mut attempt = 0;
    loop {
        match db::disable_user(&s.db, user_id).await {
            Ok(()) => break,
            Err(e) if attempt < 6 => {
                tracing::warn!(error = %e, user_id, "disabling account failed; retrying");
                tokio::time::sleep(delay).await;
                delay *= 2;
                attempt += 1;
            }
            Err(e) => return Err(e),
        }
    }
    db::audit(
        &s.db,
        "discord-bot",
        "access_removed",
        &format!("{user_id}: {reason}"),
    )
    .await;
    tracing::info!(user_id, reason, "access removed");
    Ok(())
}

/// Bring one Discord-backed account in line with Discord's current state.
/// A failed lookup is inconclusive and changes nothing.
pub async fn reconcile(s: &AppState, discord_id: &str) {
    let lock = s.user_lock(discord_id);
    let _held = lock.lock().await;
    let Ok(Some(user)) = db::get_user_by_discord(&s.db, discord_id).await else {
        return; // never signed in to Fleetcomms
    };
    if user.disabled {
        return;
    }
    let checked_at = db::stamp();
    let result = match s.discord.member_with_bot(discord_id).await {
        Ok(Membership::NotMember) => {
            remove_access(s, &user.id, "no longer in the Discord server").await
        }
        Ok(Membership::Member(m)) => match s.discord.config().map_roles(&m.roles) {
            None => remove_access(s, &user.id, "holds none of the mapped roles").await,
            Some(role) => {
                apply_role(s, &user, role, Some(&m.display_name()), checked_at, None).await
            }
        },
        Err(e) => {
            tracing::warn!(error = %e, discord_id, "membership lookup failed; leaving access unchanged");
            Ok(())
        }
    };
    if let Err(e) = result {
        tracing::error!(error = %e, user = %user.id, "failed to apply membership change");
    }
}

/// Store a role seen in Discord. Demotions end other sessions at once and drop
/// the user from voice rooms; promotions take effect at the next refresh.
pub async fn apply_role(
    s: &AppState,
    user: &db::User,
    role: fleetcomms_proto::AppRole,
    display_name: Option<&str>,
    checked_at: i64,
    keep_session: Option<&str>,
) -> anyhow::Result<()> {
    match db::apply_role(
        &s.db,
        &user.id,
        role,
        display_name,
        checked_at,
        keep_session,
    )
    .await?
    {
        db::RoleChange::Demoted { from } => {
            db::audit(
                &s.db,
                "discord",
                "role_demoted",
                &format!("{}: {from} -> {role}", user.id),
            )
            .await;
            let voice = s.voice.clone();
            let uid = user.id.clone();
            tokio::spawn(async move { voice.kick_everywhere(&uid).await });
        }
        db::RoleChange::Promoted { from } => {
            db::audit(
                &s.db,
                "discord",
                "role_promoted",
                &format!("{}: {from} -> {role}", user.id),
            )
            .await;
        }
        db::RoleChange::Unchanged | db::RoleChange::Stale => {}
    }
    Ok(())
}

async fn reconcile_all(s: AppState) {
    let ids = match db::enabled_discord_ids(&s.db).await {
        Ok(ids) => ids,
        Err(e) => {
            tracing::error!(error = %e, "could not list accounts to reconcile");
            return;
        }
    };
    tracing::info!(
        accounts = ids.len(),
        "reconciling membership after gateway connect"
    );
    for id in ids {
        reconcile(&s, &id).await;
        // Stay well inside Discord's rate limits.
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
}

struct Handler {
    state: AppState,
    guild: GuildId,
}

#[async_trait]
impl EventHandler for Handler {
    async fn ready(&self, _ctx: Context, ready: Ready) {
        tracing::info!(bot = %ready.user.name, "membership bot connected");
        tokio::spawn(reconcile_all(self.state.clone()));
    }

    async fn guild_member_removal(
        &self,
        _ctx: Context,
        guild_id: GuildId,
        user: User,
        _m: Option<Member>,
    ) {
        if guild_id == self.guild {
            reconcile(&self.state, &user.id.to_string()).await;
        }
    }

    async fn guild_ban_addition(&self, _ctx: Context, guild_id: GuildId, user: User) {
        if guild_id == self.guild {
            reconcile(&self.state, &user.id.to_string()).await;
        }
    }

    async fn guild_member_update(
        &self,
        _ctx: Context,
        _old: Option<Member>,
        _new: Option<Member>,
        event: GuildMemberUpdateEvent,
    ) {
        if event.guild_id == self.guild {
            reconcile(&self.state, &event.user.id.to_string()).await;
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
