//! Let a bridge's kicked Discord members (its puppets) back into its Armada
//! community. A moderator's Kick stands until its target joins again (CORD-02
//! §5), which a puppet never does by itself, so someone has to decide it. Lists
//! who is kicked, when, and what else would still refuse their posts. With
//! `--apply`, each Discord user named joins again by their own puppet's key;
//! nobody is let in without being named, and a ban is never touched.
//!
//!   readmit_puppets <bridge-id or prefix> [discord-user-id ...] [--apply]   (env: the portal's .env.portal)

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use bridge::client::{ConcordClient, now_ms};
use bridge::puppets::{Puppet, derive_puppet};
use bridge::relays::{Hub, RelayLike};
use concord::community::Membership;
use concord::guestbook::MemberState;
use concord::invite::stock_relays;
use concord::kinds;
use nostr::prelude::*;
use portal::env::PortalEnv;
use portal::manager::bridge_by_id;
use portal::relay_guard::filter_public_relays;
use portal::seal::unseal;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    bridge::tls::install();
    tracing_subscriber::fmt().with_ansi(false).with_env_filter(std::env::var("RUST_LOG").unwrap_or_else(|_| "error".into())).init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(unknown) = args.iter().find(|a| a.starts_with("--") && *a != "--apply") {
        bail!("unknown option {unknown}");
    }
    let apply = args.iter().any(|a| a == "--apply");
    let mut named = args.iter().filter(|a| !a.starts_with("--"));
    let Some(wanted) = named.next() else { bail!("usage: readmit_puppets <bridge-id or prefix> [discord-user-id ...] [--apply]") };
    let named: Vec<&String> = named.collect();
    if apply && named.is_empty() {
        bail!("--apply needs the Discord users to let back in, by id");
    }

    let env = PortalEnv::load()?;
    let db = bridge::db::connect(&env.database_url, 2)?;
    let ids: Vec<String> = db.get().await?.query("SELECT bridge_id::text FROM bridges WHERE bridge_id::text LIKE $1 || '%'", &[wanted]).await?.iter().map(|r| r.get(0)).collect();
    let [bridge_id] = &ids[..] else { bail!("{} bridges match {wanted:?}", ids.len()) };
    let row = bridge_by_id(&db, bridge_id).await?.context("no such bridge")?;
    let community_id = row.community_id.clone().context("the bridge has no community")?;
    let channel_id = row.concord_channel_id.clone().context("the bridge has no Armada channel")?;
    let master = unseal(&env.seal_key_hex, row.master_secret_sealed.as_deref().context("no master secret")?)?;
    let membership: Membership = serde_json::from_str(&unseal(&env.seal_key_hex, row.membership_sealed.as_deref().context("no community keys kept: start the bridge first")?)?)?;

    let authors: Vec<String> = db
        .get()
        .await?
        .query("SELECT DISTINCT author_ref FROM messages WHERE community_id = $1 AND origin = 'discord'", &[&community_id])
        .await?
        .iter()
        .map(|r| r.get(0))
        .collect();
    let puppets: Vec<Puppet> = authors.iter().filter_map(|id| derive_puppet(&master, id).ok()).collect();
    if let Some(stranger) = named.iter().find(|id| !authors.contains(id)) {
        bail!("Discord user {stranger} never posted through this community");
    }

    // Read as the bridge does: its own key, following any Refounding the kept keys predate.
    let primary = Keys::new(SecretKey::from_hex(&unseal(&env.seal_key_hex, row.primary_sk_sealed.as_deref().context("no primary key")?)?)?);
    let hub = Hub::new(Keys::generate());
    let relays = hub.relays(filter_public_relays(&membership.relays, &stock_relays()).await);
    relays.register_auth_keys(vec![primary.clone()]);
    let client = ConcordClient::new(membership, Arc::new(relays) as Arc<dyn RelayLike>, primary);
    client.sync_control().await.context("reading the community")?;
    if client.adopt_base_rotations().await.adopted.is_some() {
        client.sync_control().await.context("reading the community at its new root")?;
    }
    let folded = client.folded().context("no fold")?;
    let view = client.guestbook_view().context("the Guestbook wasn't read whole")?;
    let channel = client.channel(&channel_id).context("the bridge's Armada channel isn't readable")?;

    println!("bridge {bridge_id}: {} ({community_id})", row.community_name.as_deref().unwrap_or("?"));
    println!("Armada owner {}; now {}", folded.owner, now_ms());
    let anyone = client.post_refusal(&channel, &Keys::generate(), kinds::MESSAGE);
    println!("someone with no roles posting here would be refused: {}\n", anyone.map_or("no".to_owned(), |r| r.to_string()));
    for p in &puppets {
        let state = view.members.get(&p.pk).map_or("not in the Guestbook".to_owned(), |m| format!("{:?} at {}", m.state, m.ms));
        println!("discord {:>20}  {}  {state}{}", p.discord_user_id, p.pk, if client.is_banned(&p.pk) { ", BANNED" } else { "" });
    }
    if !apply {
        println!("\nNothing was changed.");
        return Ok(());
    }

    println!();
    for p in puppets.iter().filter(|p| named.contains(&&p.discord_user_id)) {
        if client.is_banned(&p.pk) {
            println!("discord {}: banned, left alone", p.discord_user_id);
        } else if client.member_state(&p.pk) != Some(MemberState::Kick) {
            println!("discord {}: not kicked, left alone", p.discord_user_id);
        } else {
            client.rejoin(now_ms(), Some(&p.keys)).await?;
            let refused = client.post_refusal(&channel, &p.keys, kinds::MESSAGE);
            println!("discord {}: joined again; posts refused: {}", p.discord_user_id, refused.map_or("no".to_owned(), |r| r.to_string()));
        }
    }

    // What the relays hold, not what this process remembers having sent.
    tokio::time::sleep(Duration::from_secs(3)).await;
    client.sync_control().await.context("reading the community again")?;
    let view = client.guestbook_view().context("the Guestbook wasn't read whole again")?;
    for p in &puppets {
        println!("discord {:>20}  now {:?}", p.discord_user_id, view.members.get(&p.pk).map(|m| m.state));
    }
    Ok(())
}
