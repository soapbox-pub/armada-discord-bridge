//! A bridge's Discord members (its puppets) as its community sees them: each
//! one's Nickname and picture as the Guestbook holds them (CORD-04 §10), and any
//! kind 0 profile it still has on the relays from before the bridge named
//! puppets by Nickname. With `--delete`, each such kind 0 is deleted by its own
//! puppet's key (NIP-09), and the relays are read again.
//!
//!   puppet_profiles <bridge-id or prefix> [--delete]   (env: the portal's .env.portal)

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use bridge::client::ConcordClient;
use bridge::puppets::{Puppet, derive_puppet};
use bridge::relays::{Hub, RelayLike};
use concord::community::Membership;
use concord::invite::stock_relays;
use nostr::prelude::*;
use portal::env::PortalEnv;
use portal::manager::bridge_by_id;
use portal::relay_guard::filter_public_relays;
use portal::seal::unseal;

/// Where a puppet's old kind 0 may also sit, besides the community's relays.
const PROFILE_RELAYS: &[&str] = &["wss://purplepag.es", "wss://relay.damus.io", "wss://nos.lol", "wss://relay.primal.net", "wss://relay.nostr.band"];

const ANSWER: Duration = Duration::from_secs(20);

/// Every kind 0 of `puppets` each relay serves: event id → (event, relays).
async fn kind0s(hub: &Arc<Hub>, relays: &BTreeSet<String>, puppets: &[Puppet]) -> BTreeMap<EventId, (Event, BTreeSet<String>)> {
    let filter = Filter::new().kind(Kind::Metadata).authors(puppets.iter().map(|p| p.keys.public_key()));
    let mut found: BTreeMap<EventId, (Event, BTreeSet<String>)> = BTreeMap::new();
    for url in relays {
        match tokio::time::timeout(ANSWER, hub.relays(vec![url.clone()]).query(vec![filter.clone()])).await {
            Ok(Ok(events)) => {
                for event in events {
                    found.entry(event.id).or_insert_with(|| (event.clone(), BTreeSet::new())).1.insert(url.clone());
                }
            }
            Ok(Err(error)) => println!("  ({url} didn't answer: {error:#})"),
            Err(_) => println!("  ({url} didn't answer in {} s)", ANSWER.as_secs()),
        }
    }
    found
}

fn profile_name(content: &str) -> String {
    let v: serde_json::Value = serde_json::from_str(content).unwrap_or_default();
    let field = |k: &str| v.get(k).and_then(|x| x.as_str()).filter(|s| !s.is_empty()).map(str::to_owned);
    let name = field("display_name").or_else(|| field("name")).unwrap_or_else(|| "(no name)".into());
    if field("picture").is_some() { format!("{name:?} with a picture") } else { format!("{name:?}") }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    bridge::tls::install();
    tracing_subscriber::fmt().with_ansi(false).with_env_filter(std::env::var("RUST_LOG").unwrap_or_else(|_| "error".into())).init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(wanted) = args.iter().find(|a| !a.starts_with("--")) else { bail!("usage: puppet_profiles <bridge-id or prefix> [--delete]") };
    let delete = args.iter().any(|a| a == "--delete");

    let env = PortalEnv::load()?;
    let db = bridge::db::connect(&env.database_url, 2)?;
    let ids: Vec<String> = db.get().await?.query("SELECT bridge_id::text FROM bridges WHERE bridge_id::text LIKE $1 || '%'", &[wanted]).await?.iter().map(|r| r.get(0)).collect();
    let [bridge_id] = &ids[..] else { bail!("{} bridges match {wanted:?}", ids.len()) };
    let row = bridge_by_id(&db, bridge_id).await?.context("no such bridge")?;
    let community_id = row.community_id.clone().context("the bridge has no community")?;
    let master = unseal(&env.seal_key_hex, row.master_secret_sealed.as_deref().context("no master secret")?)?;
    let membership: Membership = serde_json::from_str(&unseal(&env.seal_key_hex, row.membership_sealed.as_deref().context("no community keys kept: start the bridge first")?)?)?;
    println!("bridge {bridge_id}: {} ({community_id})", row.community_name.as_deref().unwrap_or("?"));

    // Everyone from Discord who posted or reacted through the community.
    let authors: Vec<String> = db
        .get()
        .await?
        .query(
            "SELECT DISTINCT author_ref FROM messages WHERE community_id = $1 AND origin = 'discord'
             UNION SELECT DISTINCT r.author_ref FROM reaction_mappings r JOIN messages m ON m.concord_rumor_id = r.rumor_id
             WHERE m.community_id = $1 AND r.origin = 'discord'",
            &[&community_id],
        )
        .await?
        .iter()
        .map(|r| r.get(0))
        .collect();
    let puppets: Vec<Puppet> = authors.iter().filter_map(|id| derive_puppet(&master, id).ok()).collect();

    // Read as the bridge does: its own key, following any Refounding the kept keys predate.
    let primary = Keys::new(SecretKey::from_hex(&unseal(&env.seal_key_hex, row.primary_sk_sealed.as_deref().context("no primary key")?)?)?);
    let hub = Hub::new(Keys::generate());
    let community_relays = filter_public_relays(&membership.relays, &stock_relays()).await;
    let relays = hub.relays(community_relays.clone());
    relays.register_auth_keys(vec![primary.clone()]);
    let client = ConcordClient::new(membership, Arc::new(relays) as Arc<dyn RelayLike>, primary);
    client.sync_control().await.context("reading the community")?;
    let base = client.adopt_base_rotations().await;
    if let Some(epoch) = base.adopted {
        println!("followed a Refounding to root epoch {epoch}");
        client.sync_control().await.context("reading the community at its new root")?;
    }
    let folded = client.folded().context("no fold")?;
    let view = client.guestbook_view().context("the Guestbook wasn't read whole")?;
    println!(
        "root epoch {}; ranked roles: {}; @everyone may change their own Nickname: {}",
        client.community().root_epoch,
        folded.ranked,
        folded.roster.everyone.map_or("no @everyone set, so anyone may".to_owned(), |e| (e & concord::roles::perm::CHANGE_NICKNAME != 0).to_string()),
    );

    let mut search: BTreeSet<String> = community_relays.iter().cloned().collect();
    search.extend(stock_relays());
    search.extend(PROFILE_RELAYS.iter().map(|s| s.to_string()));
    println!("searching {} relays for kind 0s: {}", search.len(), search.iter().cloned().collect::<Vec<_>>().join(" "));
    let found = kind0s(&hub, &search, &puppets).await;

    println!("\n{} puppets:", puppets.len());
    for p in &puppets {
        let nick = view.nicknames.get(&p.pk).map_or("none".to_owned(), |n| format!("{n:?}"));
        let picture = if view.pictures.contains_key(&p.pk) { " with a picture" } else { "" };
        let state = view.members.get(&p.pk).map_or("not in the Guestbook".to_owned(), |m| format!("{:?}", m.state));
        println!("  discord {:>20}  {}  ({state})", p.discord_user_id, p.keys.public_key().to_bech32()?);
        println!("      Nickname: {nick}{picture}");
        let mine: Vec<_> = found.values().filter(|(e, _)| e.pubkey == p.keys.public_key()).collect();
        // What the bridge would decide for it, named as its kind 0 named it.
        let named = mine.first().map(|(e, _)| profile_name(&e.content)).unwrap_or_default();
        let named = concord::guestbook::nickname_from(named.split('"').nth(1).unwrap_or("Discord user"));
        let decision = client.own_nickname(&p.pk, &named, concord::guestbook::WantedPicture::Keep).map(|d| match d {
            concord::guestbook::OwnNickname::Stands => "stands".to_owned(),
            concord::guestbook::OwnNickname::Barred => "barred".to_owned(),
            concord::guestbook::OwnNickname::Carry(_) => "carry onto the live epoch".to_owned(),
            concord::guestbook::OwnNickname::Write { keep } => format!("write (picture kept: {})", keep.is_some()),
        });
        println!("      may name itself: {}; the bridge would: {}", concord::guestbook::may_name(&folded, &p.pk, &p.pk), decision.as_deref().unwrap_or("nothing (Guestbook unread)"));
        if mine.is_empty() {
            println!("      kind 0: none found");
        }
        for (event, on) in mine {
            println!("      kind 0: {} ({}), on {}", profile_name(&event.content), event.id.to_hex().get(..12).unwrap_or_default(), on.iter().cloned().collect::<Vec<_>>().join(" "));
        }
    }
    if !delete {
        println!("\n{} kind 0s found. Nothing was changed; run again with --delete to delete them.", found.len());
        return Ok(());
    }

    println!("\ndeleting {} kind 0s, each by its own puppet's key (NIP-09):", found.len());
    for (id, (event, on)) in &found {
        let puppet = puppets.iter().find(|p| p.keys.public_key() == event.pubkey).context("a kind 0 by no puppet")?;
        let tags = [vec!["e".to_owned(), id.to_hex()], vec!["a".to_owned(), format!("0:{}:", event.pubkey.to_hex())], vec!["k".to_owned(), "0".to_owned()]];
        let tags = tags.into_iter().map(Tag::parse).collect::<Result<Vec<_>, _>>()?;
        let deletion = EventBuilder::new(Kind::EventDeletion, "").tags(tags).finalize(&puppet.keys)?;
        let targets: BTreeSet<&String> = on.iter().chain(community_relays.iter()).collect();
        for url in targets {
            let sent = tokio::time::timeout(ANSWER, hub.relays(vec![url.clone()]).publish(&deletion)).await;
            let outcome = match sent {
                Ok(Ok(())) => "accepted".to_owned(),
                Ok(Err(error)) => format!("{error:#}"),
                Err(_) => "no answer".to_owned(),
            };
            println!("  {} by discord {} on {url}: {outcome}", id.to_hex().get(..12).unwrap_or_default(), puppet.discord_user_id);
        }
    }

    tokio::time::sleep(Duration::from_secs(3)).await;
    let left = kind0s(&hub, &search, &puppets).await;
    println!("\nread again: {} of {} kind 0s still served", left.len(), found.len());
    for (id, (_, on)) in &left {
        println!("  {} still on {}", id.to_hex().get(..12).unwrap_or_default(), on.iter().cloned().collect::<Vec<_>>().join(" "));
    }
    Ok(())
}
