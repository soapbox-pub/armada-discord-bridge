//! The bridge bot: one npub per (community, Discord server), shared by every
//! channel linked between them, as their puppets' master secret is.
//!
//! Sharing it widens what the npub can be handed, not what a bridge reads:
//! each bridge keeps the key of its own private channel only (see
//! `Membership` in `start_inner`), and a channel is still mirrored only once
//! its own link is confirmed.

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use anyhow::Context;
use bridge::client::{ConcordClient, OpenedChat, SendChat, now_ms};
use bridge::relays::RelayLike;
use concord::roles::perm;
use futures_util::future::BoxFuture;
use nostr::prelude::{Keys, SecretKey};
use regex::Regex;

use super::{BridgeManager, BridgeRow, Running, lock};
use crate::seal::{seal, unseal};

pub static UNLINK_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^/bridge unlink$").unwrap());

/// How long one try at leaving a community may take, and the waits between.
const LEAVE_DEADLINE: Duration = Duration::from_secs(90);
const LEAVE_RETRIES: [Duration; 2] = [Duration::from_secs(20), Duration::from_secs(120)];

impl BridgeManager {
    /// The pairing's bot: its sealed key and npub (hex), minted by its first
    /// link. Raced links settle on one, as `shared_master_secret` does, whose
    /// row this one fills in.
    pub(super) async fn shared_primary(&self, community_id: &str, guild_id: &str) -> anyhow::Result<(Vec<u8>, String)> {
        let candidate = Keys::generate();
        let sealed = seal(&self.env.seal_key_hex, &candidate.secret_key().to_secret_hex())?;
        let db = self.pool.get().await?;
        db.execute(
            "UPDATE guild_community_secrets SET primary_sk_sealed = $3, primary_pk = $4
             WHERE community_id = $1 AND discord_guild_id = $2 AND primary_sk_sealed IS NULL",
            &[&community_id, &guild_id, &sealed, &candidate.public_key().to_hex()],
        )
        .await?;
        let row = db
            .query_one(
                "SELECT primary_sk_sealed, primary_pk FROM guild_community_secrets WHERE community_id = $1 AND discord_guild_id = $2",
                &[&community_id, &guild_id],
            )
            .await?;
        // Its last channel unlinked between the two: the caller tries again.
        let sealed: Option<Vec<u8>> = row.get(0);
        let pk: Option<String> = row.get(1);
        Ok((sealed.context("the bridge's identity was let go meanwhile")?, pk.context("the bridge's identity has no npub")?))
    }

    /// Whether another bridge that is, or could be, brought up uses `pk`.
    async fn identity_in_use(&self, pk: &str) -> anyhow::Result<bool> {
        let row = self
            .pool
            .get()
            .await?
            .query_one("SELECT EXISTS (SELECT 1 FROM bridges WHERE primary_pk = $1 AND status IN ('active', 'pending_confirm', 'paused', 'severed'))", &[&pk])
            .await?;
        Ok(row.get(0))
    }

    /// `row` was unlinked (its keys are read from before that): when its bot
    /// has no channel left, forget the bot and return its key, to leave with.
    pub(super) async fn release_identity(&self, row: &BridgeRow) -> anyhow::Result<Option<Keys>> {
        let (Some(sealed), Some(pk)) = (row.primary_sk_sealed.as_deref(), row.primary_pk.as_deref()) else { return Ok(None) };
        let _identities = self.identities.lock().await;
        if self.identity_in_use(pk).await? {
            return Ok(None);
        }
        self.pool
            .get()
            .await?
            .execute("UPDATE guild_community_secrets SET primary_sk_sealed = NULL, primary_pk = NULL WHERE primary_pk = $1", &[&pk])
            .await?;
        Ok(Some(Keys::new(SecretKey::from_hex(&unseal(&self.env.seal_key_hex, sealed)?)?)))
    }

    /// Take a bot with no channel left out of the community's member list. Its
    /// key is gone from the database by now, so nothing else ever could.
    /// Boxed: it may open a community, whose handlers call `stop`, its caller.
    pub(super) fn leave_community(self: Arc<Self>, row: BridgeRow, client: Option<Arc<ConcordClient>>, keys: Keys) -> BoxFuture<'static, ()> {
        Box::pin(async move { self.leave_with_retries(row, client, keys).await })
    }

    async fn leave_with_retries(&self, row: BridgeRow, client: Option<Arc<ConcordClient>>, keys: Keys) {
        for wait in LEAVE_RETRIES.iter().copied().map(Some).chain([None]) {
            let error = match tokio::time::timeout(LEAVE_DEADLINE, self.try_leave(&row, client.clone(), &keys)).await {
                Ok(Ok(left)) => {
                    if left {
                        tracing::info!(bridge = %row.bridge_id, "its bot left the community: no channel uses it any more");
                    }
                    return;
                }
                Ok(Err(error)) => format!("{error:#}"),
                Err(_) => "timed out".to_owned(),
            };
            tracing::warn!(bridge = %row.bridge_id, %error, "couldn't leave the community");
            if let Some(wait) = wait {
                tokio::time::sleep(wait).await;
            }
        }
    }

    async fn try_leave(&self, row: &BridgeRow, client: Option<Arc<ConcordClient>>, keys: &Keys) -> anyhow::Result<bool> {
        let running = row.community_id.as_deref().and_then(|id| self.community_clients(id, "").into_iter().next());
        // Held to the end of the call: the client reads through its fold.
        let mut _opened = None;
        let client = match client.or(running) {
            Some(client) => client,
            // Paused, with nothing else of the community up.
            None => {
                let membership = self.kept_membership(row).context("no community keys kept to leave with")?;
                let community = self.community(&membership).await?;
                community.relays.register_auth_keys(vec![keys.clone()]);
                let folded = community.runtime.folded().context("community has no fold")?;
                let base = community.runtime.intake_base_rotations(keys, &membership, &folded).await;
                if base.excluded.is_some() {
                    return Ok(false);
                }
                if base.adopted.is_some() {
                    community.runtime.adopt_base(&base.community).await?;
                }
                let client = community.runtime.client_for(base.community, keys.clone());
                _opened = Some(community);
                client
            }
        };
        client.leave(now_ms(), keys).await
    }

    /// `/bridge unlink` in an active bridge's Armada channel, from someone who
    /// could have refused the link: one bot serves every channel, so kicking it
    /// no longer takes a single channel off the bridge. True when the message
    /// was one, obeyed or not.
    pub(super) async fn on_unlink_command(&self, rb: &Arc<Running>, chat: &OpenedChat) -> bool {
        if chat.kind() != concord::kinds::MESSAGE || !UNLINK_RE.is_match(chat.content().trim()) {
            return false;
        }
        // A subscription replays the last minute: one that unlinked the bridge
        // before this one must not unlink it too.
        if chat.ms < rb.started_ms {
            return true;
        }
        let allowed = !rb.client.is_banned(chat.author()) && rb.client.is_authorized(chat.author(), perm::MANAGE_CHANNELS);
        let reply = if allowed { "Unlinked. This channel is no longer mirrored with Discord." } else { "Only members who can manage channels can unlink this channel." };
        let _ = rb.client.send_chat(&rb.channel(), SendChat::message(rb.primary(), reply)).await;
        if allowed
            && let Err(error) = self.stop(&rb.id, "unlinked", Some("unlinked from Armada by a moderator")).await
        {
            tracing::error!(bridge = %rb.id, error = %format!("{error:#}"), "couldn't unlink a bridge on /bridge unlink");
        }
        true
    }

    /// The bridges paused by the same Kick as `row`: they share its bot, so
    /// letting it back in is letting all of them back in.
    pub(super) async fn kicked_with(&self, row: &BridgeRow) -> anyhow::Result<Vec<BridgeRow>> {
        let sql = format!(
            "SELECT {} FROM bridges WHERE primary_pk = $1 AND bridge_id <> ($2::text)::uuid AND status = 'paused' AND options->>'pausedFor' = $3 ORDER BY created_at",
            super::BRIDGE_COLUMNS
        );
        let rows = self.pool.get().await?.query(&sql, &[&row.primary_pk, &row.bridge_id, &super::KICKED]).await?;
        Ok(rows.iter().map(BridgeRow::from_row).collect())
    }

    /// Whether `pk`'s profile, inbox list and commands are still to be
    /// published this run; claimed by the first of its bridges to start.
    pub(super) fn claim_announcement(&self, pk: &str) -> bool {
        lock(&self.announced).insert(pk.to_owned())
    }
}
