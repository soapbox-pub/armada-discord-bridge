//! Discord members an Armada moderator kicked. A Kick stands until its target
//! joins again (CORD-02 §5), and a puppet never does by itself, so the person
//! who set the bridge up decides it from the portal, as they do for a kicked
//! bridge (`BridgeManager::resume`). A ban is a moderator's alone to lift.

use std::sync::Arc;

use anyhow::Context;
use bridge::client::{ConcordClient, now_ms};
use bridge::puppets::{Puppet, derive_puppet};
use concord::guestbook::MemberState;
use serde_json::{Value, json};

use super::{BridgeManager, lock};
use crate::seal::unseal;

/// Names are asked of Discord one request each: past this many, ids stand in.
const NAMES_MAX: usize = 25;

impl BridgeManager {
    /// The puppets of a pairing's Discord members that stand kicked, and the
    /// client that reads them. Empty while the Guestbook is unread.
    async fn kicked_puppets(&self, bridge_id: &str) -> anyhow::Result<(Arc<ConcordClient>, Vec<Puppet>)> {
        let rb = lock(&self.running).get(bridge_id).cloned().context("the bridge isn't running")?;
        let link = &rb.link;
        let db = self.pool.get().await?;
        let sealed: Vec<u8> = db
            .query_one("SELECT master_secret_sealed FROM guild_community_secrets WHERE community_id = $1 AND discord_guild_id = $2", &[&link.community_id, &link.discord_guild_id])
            .await?
            .get(0);
        let master = unseal(&self.env.seal_key_hex, &sealed)?;
        // By channel, which is indexed: by community alone this read the whole
        // table each time a bridge's page opened (2026-12-22).
        let authors = db
            .query(
                "SELECT DISTINCT author_ref FROM messages
                 WHERE tenant_id = 'default' AND community_id = $1 AND origin = 'discord'
                   AND discord_channel_id = ANY(ARRAY(SELECT DISTINCT discord_channel_id FROM bridges
                     WHERE community_id = $1 AND discord_guild_id = $2 AND discord_channel_id IS NOT NULL))",
                &[&link.community_id, &link.discord_guild_id],
            )
            .await?;
        let client = rb.client.clone();
        let kicked = authors
            .iter()
            .filter_map(|r| derive_puppet(&master, r.get(0)).ok())
            .filter(|p| !client.is_banned(&p.pk) && client.member_state(&p.pk) == Some(MemberState::Kick))
            .collect();
        Ok((client, kicked))
    }

    /// The Discord members kicked on Armada, for the bridge's page.
    pub async fn kicked_members(&self, bridge_id: &str) -> anyhow::Result<Vec<Value>> {
        if !self.is_live(bridge_id) {
            return Ok(vec![]);
        }
        let (_, kicked) = self.kicked_puppets(bridge_id).await?;
        let adapter = self.adapter();
        let mut members = Vec::with_capacity(kicked.len());
        for (i, p) in kicked.iter().enumerate() {
            let name = match &adapter {
                Some(a) if i < NAMES_MAX => tokio::time::timeout(super::STAGE_NAMES, a.user_name(&p.discord_user_id)).await.ok().and_then(Result::ok),
                _ => None,
            };
            members.push(json!({ "id": p.discord_user_id, "name": name }));
        }
        Ok(members)
    }

    /// Have the named Discord members' puppets join again. Only ones standing
    /// kicked do; returns how many.
    pub async fn readmit(&self, bridge_id: &str, discord_user_ids: &[String]) -> anyhow::Result<usize> {
        let (client, kicked) = self.kicked_puppets(bridge_id).await?;
        let mut readmitted = 0;
        for p in kicked.iter().filter(|p| discord_user_ids.contains(&p.discord_user_id)) {
            client.rejoin(now_ms(), Some(&p.keys)).await?;
            readmitted += 1;
        }
        tracing::info!(bridge = %bridge_id, readmitted, "let kicked Discord members back in, on the bridge owner's word");
        Ok(readmitted)
    }
}
