//! The shared community runtime over an in-memory relay that, like the real
//! ones, caps standing subscriptions per connection.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use bridge::client::{OpenedChat, SendChat};
use bridge::community::{CommunityRuntime, RESUBSCRIBE_SETTLE};
use bridge::relays::{MemoryRelay, Read, RelayLike};
use concord::community::{Membership, PrivateChannelKey};
use concord::control::{build_channel_edition, build_metadata_edition, seal_edition};
use concord::derive::edition_binding;
use concord::edition::{EditionMeta, build_edition_rumor};
use concord::nostr::prelude::*;
use serde_json::json;

const CAP: usize = 3;

struct World {
    relay: MemoryRelay,
    owner: Keys,
    community: Membership,
}

fn world() -> World {
    let owner = Keys::generate();
    let community = Membership::mint("Test", &owner.public_key().to_hex(), vec!["wss://relay.example".into()], 0);
    let relay = MemoryRelay::new();
    relay.cap_subscriptions(CAP);
    // The owner's genesis metadata, which a start authenticates the root by (CORD-05 §1).
    let genesis = build_metadata_edition(&community.id(), &json!({ "name": "Test" }), &EditionMeta::first(&owner.public_key().to_hex(), None)).unwrap();
    relay.inject(seal_edition(&genesis, &community.control_write_stream().unwrap(), &owner).unwrap());
    World { relay, owner, community }
}

impl World {
    fn channel(&self, id: [u8; 32], name: &str, private: bool) {
        let owner = self.owner.public_key().to_hex();
        let rumor = build_channel_edition(&id, &json!({ "name": name, "private": private }), &EditionMeta::first(&owner, None)).unwrap();
        self.relay.inject(seal_edition(&rumor, &self.community.control_write_stream().unwrap(), &self.owner).unwrap());
    }

    /// Have only `writer` post in the Channel `id`, at an address of its own (CORD-03 §1).
    fn restrict(&self, id: &[u8; 32], writer: &Keys) {
        use concord::roster::{VSK_RANKED_ROLE, VSK_WRITERS, everyone_to_json};
        use concord::writers::{Spell, empty_ledger, ledger_appended, ledger_to_json};
        let (cid, owner, channel) = (self.community.id(), self.owner.public_key().to_hex(), hex::encode(id));
        let spell = Spell::Writer { epoch: 1, pk: writer.public_key().to_hex(), root: 0, by: owner.clone(), certifier: None };
        let ledger = ledger_appended(&empty_ledger(&channel), bridge::client::now_ms(), spell).unwrap();
        // Ledgers count only where the Roles are ranked.
        let everyone = everyone_to_json(concord::roles::perm::EVERYONE_DEFAULT, Some(&[channel]));
        for (vsk, entity, content) in [
            (VSK_RANKED_ROLE, concord::derive::everyone_locator(&cid), everyone),
            (VSK_WRITERS, concord::derive::writers_locator(&cid, id), ledger_to_json(&ledger)),
        ] {
            let rumor = build_edition_rumor(vsk, &entity, content, &EditionMeta::first(&owner, None).marked(&edition_binding(&cid)));
            self.relay.inject(seal_edition(&rumor, &self.community.control_write_stream().unwrap(), &self.owner).unwrap());
        }
    }

    async fn open(&self, cursors: Arc<Mutex<usize>>) -> Arc<CommunityRuntime> {
        let on_cursor = Arc::new(move |_: String, _: u64| *cursors.lock().unwrap() += 1);
        CommunityRuntime::open(self.community.clone(), Arc::new(self.relay.clone()), Some(on_cursor)).await.unwrap()
    }
}

type Inbox = Arc<Mutex<Vec<OpenedChat>>>;

fn inbox() -> (Inbox, bridge::client::ChatHandler) {
    let got: Inbox = Arc::default();
    let g = got.clone();
    (got, Arc::new(move |c| g.lock().unwrap().push(c)))
}

/// Wait for the debounced resubscribe to have happened; `channel()` lookups
/// are slow enough in a debug build that a fixed sleep is not.
async fn eventually(what: &str, done: impl Fn() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn heard(inbox: &Inbox, n: usize) {
    eventually("delivery", || inbox.lock().unwrap().len() >= n).await;
}

#[tokio::test]
async fn thirty_bridges_share_two_subscriptions_and_each_hears_only_its_channel() {
    let w = world();
    let ids: Vec<[u8; 32]> = (0..30).map(|_| concord::random32()).collect();
    for (i, id) in ids.iter().enumerate() {
        w.channel(*id, &format!("c{i}"), false);
    }
    let cursors = Arc::new(Mutex::new(0));
    let rt = w.open(cursors.clone()).await;

    let mut bridges = Vec::new();
    for (i, id) in ids.iter().enumerate() {
        let client = rt.client_for(w.community.clone(), Keys::generate());
        let channel = client.channel(&hex::encode(id)).expect("folded");
        let (got, on_chat) = inbox();
        let attachment = rt.attach(&format!("b{i}"), client.clone(), channel.clone(), on_chat);
        // One is yet to catch up: were it started again, it would go on from here instead.
        if i > 0 {
            attachment.caught_up();
        }
        bridges.push((client, channel, got, attachment));
    }
    // Control plus one merged chat REQ, however many bridges: the cap of 3
    // would have refused a REQ per bridge from the second bridge on.
    eventually("the chat REQ", || w.relay.open_subscriptions() == 2).await;
    assert_eq!(w.relay.refused_subscriptions(), 0);

    let alice = Keys::generate();
    for (i, (client, channel, _, _)) in bridges.iter().enumerate() {
        client.send_chat(channel, SendChat::message(&alice, format!("hello {i}"))).await.unwrap();
    }
    for (_, _, got, _) in &bridges {
        heard(got, 1).await;
    }
    for (i, (_, channel, got, _)) in bridges.iter().enumerate() {
        let got = got.lock().unwrap();
        assert_eq!(got.len(), 1, "bridge {i}");
        assert_eq!(got[0].content(), format!("hello {i}"));
        assert_eq!(got[0].channel_id_hex, channel.id_hex);
    }
    assert_eq!(*cursors.lock().unwrap(), 29);

    // And the cap is real: a REQ per bridge, as before, is refused past it.
    let _per_bridge: Vec<_> = bridges.iter().map(|(c, ch, _, _)| c.subscribe_channel(ch, Arc::new(|_| {}), None)).collect();
    assert_eq!(w.relay.refused_subscriptions(), 30 - (CAP - 2));
}

#[tokio::test]
async fn detaching_narrows_the_subscription_and_the_last_one_closes_it() {
    let w = world();
    let (a, b) = (concord::random32(), concord::random32());
    w.channel(a, "a", false);
    w.channel(b, "b", false);
    let rt = w.open(Arc::default()).await;
    let ca = rt.client_for(w.community.clone(), Keys::generate());
    let cb = rt.client_for(w.community.clone(), Keys::generate());
    let (va, vb) = (ca.channel(&hex::encode(a)).unwrap(), cb.channel(&hex::encode(b)).unwrap());
    let (got_a, on_a) = inbox();
    let (got_b, on_b) = inbox();
    let att_a = rt.attach("a", ca.clone(), va.clone(), on_a);
    let att_b = rt.attach("b", cb.clone(), vb.clone(), on_b);
    eventually("the chat REQ", || w.relay.open_subscriptions() == 2).await;

    drop(att_b);
    assert_eq!(rt.bridges(), 1);
    // The REQ is replaced in place, so wait for one naming only a's streams.
    tokio::time::sleep(RESUBSCRIBE_SETTLE * 3).await;
    let alice = Keys::generate();
    ca.send_chat(&va, SendChat::message(&alice, "to a")).await.unwrap();
    cb.send_chat(&vb, SendChat::message(&alice, "to b")).await.unwrap();
    heard(&got_a, 1).await;
    assert!(got_b.lock().unwrap().is_empty(), "a detached bridge hears nothing");

    drop(att_a);
    eventually("the chat REQ to close", || w.relay.open_subscriptions() == 1).await;
    drop(rt);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(w.relay.open_subscriptions(), 0);
}

/// Since when the one chat REQ open asks for each of `channel`'s addresses, once it names
/// them all.
async fn chat_since(w: &World, channel: &concord::community::ChannelView) -> Vec<u64> {
    let since = || {
        let asked: Vec<Filter> = w.relay.asked().into_iter().flatten().collect();
        let of = |pk: &PublicKey| {
            let mut naming = asked.iter().filter(|f| f.authors.as_ref().is_some_and(|authors| authors.contains(pk)));
            let since = naming.next()?.since?;
            assert!(naming.next().is_none(), "in place of the one before it");
            Some(since.as_secs())
        };
        bridge::client::channel_addresses(channel).iter().map(of).collect::<Option<Vec<_>>>()
    };
    eventually("the chat REQ", || since().is_some()).await;
    assert_eq!(w.relay.open_subscriptions(), 2);
    since().unwrap()
}

#[tokio::test]
async fn a_replaced_chat_req_goes_on_from_what_was_last_read() {
    let w = world();
    let ids: Vec<[u8; 32]> = (0..4).map(|_| concord::random32()).collect();
    for (i, id) in ids.iter().enumerate() {
        w.channel(*id, &format!("c{i}"), false);
    }
    let rt = w.open(Arc::default()).await;
    let now = || bridge::client::now_ms() / 1000;
    let alice = Keys::generate();
    let clients: Vec<_> = ids.iter().map(|_| rt.client_for(w.community.clone(), Keys::generate())).collect();
    let channels: Vec<_> = ids.iter().zip(&clients).map(|(id, client)| client.channel(&hex::encode(id)).expect("folded")).collect();
    // Dated `at` for the relays, which is all they go by.
    let say = |i: usize, text: &str, at: u64| {
        let stream = channels[i].current();
        let tags = concord::stream::channel_binding_tags(&channels[i].id_hex, stream.epoch);
        let rumor = concord::rumor::Rumor::new(concord::kinds::MESSAGE, text, tags, &alice.public_key().to_hex(), Some(at * 1000), None);
        let wrap = concord::stream::seal_and_wrap(&rumor, concord::kinds::Plane::Chat, &(&stream.key).into(), &alice, Default::default()).unwrap();
        let dated = UnsignedEvent::new(wrap.pubkey, Timestamp::from_secs(at), wrap.kind, wrap.tags, wrap.content);
        w.relay.inject(dated.finalize(&stream.key.keys).unwrap());
    };
    let before = now();
    (0..3).for_each(|i| say(i, "history", before - 200));
    let inboxes: Vec<_> = ids.iter().map(|_| inbox()).collect();
    let attach = |i: usize| rt.attach(&format!("b{i}"), clients[i].clone(), channels[i].clone(), inboxes[i].1.clone());
    let texts = |i: usize| inboxes[i].0.lock().unwrap().iter().map(|chat| chat.content().to_owned()).collect::<Vec<_>>();

    // The first asks for what is new, give or take a sender's clock.
    let _first = attach(0);
    let since = async |i: usize| chat_since(&w, &channels[i]).await[0];
    let first = since(0).await;
    assert!((before - 60..=now() - 60).contains(&first));

    // The next goes on from there: a relay that was out of reach in between is asked for
    // this one alone. And what its bridge is new to, it asks for as the first did.
    let _second = attach(1);
    assert!((before - 60..=now() - 60).contains(&since(1).await));
    assert_eq!(since(0).await, first - 300);

    // And from the newest that came, but from no later than now.
    let ahead = now() + 3_600;
    say(0, "live", now());
    say(1, "ahead", ahead);
    heard(&inboxes[1].0, 1).await;
    let _third = attach(2);
    since(2).await;
    let third = since(0).await;
    assert!((before - 300..=now() - 300).contains(&third), "{third} {before}");

    // What it had before is not delivered again, nor what was there before a bridge.
    say(0, "last", now());
    heard(&inboxes[0].0, 2).await;
    assert_eq!((texts(0), texts(1), texts(2)), (vec!["live".to_owned(), "last".into()], vec!["ahead".to_owned()], vec![]));
}

#[tokio::test]
async fn a_chat_req_that_ended_is_made_anew() {
    let w = world();
    let (a, b) = (concord::random32(), concord::random32());
    w.channel(a, "a", false);
    w.channel(b, "b", false);
    let rt = w.open(Arc::default()).await;
    let client = rt.client_for(w.community.clone(), Keys::generate());
    let (va, vb) = (client.channel(&hex::encode(a)).unwrap(), client.channel(&hex::encode(b)).unwrap());
    let (got, on_chat) = inbox();
    w.relay.cap_subscriptions(1);
    let _a = rt.attach("a", client.clone(), va.clone(), on_chat.clone());
    eventually("the chat REQ to be refused", || w.relay.refused_subscriptions() == 1).await;
    w.relay.cap_subscriptions(CAP);
    let _b = rt.attach("b", client.clone(), vb.clone(), on_chat);
    chat_since(&w, &vb).await;
    client.send_chat(&va, SendChat::message(&Keys::generate(), "to a")).await.unwrap();
    heard(&got, 1).await;
}

#[tokio::test]
async fn a_private_key_vended_to_one_bridge_stays_with_that_bridge() {
    let w = world();
    let (public, private) = (concord::random32(), concord::random32());
    w.channel(public, "general", false);
    w.channel(private, "mods", true);
    let rt = w.open(Arc::default()).await;

    // Bridge A was let into #mods; bridge B, same community, was not.
    let mut with_key = w.community.clone();
    with_key.private_channels.push(PrivateChannelKey {
        id: hex::encode(private),
        key: hex::encode(concord::random32()),
        epoch: 0,
        name: "mods".into(),
        priors: vec![],
    });
    let ca = rt.client_for(with_key, Keys::generate());
    let cb = rt.client_for(w.community.clone(), Keys::generate());
    let mods = ca.channel(&hex::encode(private)).expect("A holds the key");
    assert!(cb.channel(&hex::encode(private)).is_none(), "B must not see a room it was not let into");

    let (got_a, on_a) = inbox();
    let (got_b, on_b) = inbox();
    let _a = rt.attach("a", ca.clone(), mods.clone(), on_a);
    let _b = rt.attach("b", cb.clone(), cb.channel(&hex::encode(public)).unwrap(), on_b);
    eventually("the chat REQ", || w.relay.open_subscriptions() == 2).await;
    ca.send_chat(&mods, SendChat::message(&Keys::generate(), "secret")).await.unwrap();
    heard(&got_a, 1).await;
    assert!(got_b.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_key_taken_while_running_moves_the_shared_chat_req() {
    let w = world();
    let private = concord::random32();
    w.channel(private, "mods", true);
    let rt = w.open(Arc::default()).await;
    let key = |k: [u8; 32], epoch: u64| PrivateChannelKey { id: hex::encode(private), key: hex::encode(k), epoch, name: "mods".into(), priors: vec![] };
    let mut held = w.community.clone();
    held.private_channels.push(key(concord::random32(), 0));
    let client = rt.client_for(held.clone(), Keys::generate());
    let (got, on_chat) = inbox();
    let attachment = rt.attach("a", client.clone(), client.channel(&hex::encode(private)).unwrap(), on_chat);
    eventually("the chat REQ", || w.relay.open_subscriptions() == 2).await;

    // The client takes epoch 1 (as follow_channel_keys would) and the runtime
    // is told: the attachment's view, and the REQ under it, move to the new stream.
    held.private_channels[0] = key(concord::random32(), 1);
    client.set_community(held);
    rt.refresh();
    let at_new_epoch = || attachment.channel().is_some_and(|c| c.streams.iter().any(|s| s.epoch == 1));
    eventually("the attachment's view to move", at_new_epoch).await;
    tokio::time::sleep(RESUBSCRIBE_SETTLE * 2).await;
    let mods = client.channel(&hex::encode(private)).unwrap();
    client.send_chat(&mods, SendChat::message(&Keys::generate(), "after the rotation")).await.unwrap();
    heard(&got, 1).await;
    assert_eq!(got.lock().unwrap()[0].epoch, 1);
}

#[tokio::test]
async fn what_a_writer_posts_under_a_new_key_waits_until_the_bridge_has_it() {
    use concord::kinds::{self, Plane};
    let w = world();
    let (news, writer) = (concord::random32(), Keys::generate());
    let id = hex::encode(news);
    w.channel(news, "news", true);
    w.restrict(&news, &writer);
    let cursors = Arc::new(Mutex::new(0));
    let rt = w.open(cursors.clone()).await;
    let with_key = |epoch: u64| {
        let mut held = w.community.clone();
        held.private_channels.push(PrivateChannelKey { id: id.clone(), key: hex::encode(concord::random32()), epoch, name: "news".into(), priors: vec![] });
        held
    };
    let client = rt.client_for(with_key(0), Keys::generate());
    let (got, on_chat) = inbox();
    let attached = rt.attach("a", client.clone(), client.channel(&id).unwrap(), on_chat);
    attached.caught_up();
    chat_since(&w, &client.channel(&id).unwrap()).await;

    // The Channel's key moves, and one of them posts under it before the bridge has it.
    let moved = with_key(1);
    let theirs = rt.client_for(moved.clone(), Keys::generate()).channel(&id).unwrap();
    let say = |text: &str| {
        let read: concord::stream::StreamKey = (&theirs.current().key).into();
        let at_writer = concord::stream::StreamKey { pk: writer.public_key(), sk: Some(writer.secret_key().clone()), ..read };
        let mut tags = concord::stream::channel_binding_tags(&id, 1);
        tags.push(vec!["wepoch".into(), "1".into()]);
        let author = Keys::generate();
        let rumor = concord::rumor::Rumor::new(kinds::MESSAGE, text, tags, &author.public_key().to_hex(), Some(bridge::client::now_ms()), None);
        w.relay.inject(concord::stream::seal_and_wrap(&rumor, Plane::Chat, &at_writer, &author, Default::default()).unwrap());
    };
    say("one");
    say("two");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(got.lock().unwrap().is_empty());
    // Nor has a catch-up read them, so the next one is to go on from before them.
    let (missed, read_to) = client.backfill_channel(&client.channel(&id).unwrap(), 0, 500).await.unwrap();
    assert!(missed.is_empty() && read_to.is_none());

    client.set_community(moved);
    rt.refresh();
    heard(&got, 2).await;
    chat_since(&w, &client.channel(&id).unwrap()).await;
    say("three");
    heard(&got, 3).await;
    assert_eq!(got.lock().unwrap().iter().map(|chat| chat.content().to_owned()).collect::<Vec<_>>(), ["one", "two", "three"]);
    assert_eq!(*cursors.lock().unwrap(), 3);
}

/// Folded for good, half a Control Plane has no old Channels, Roles or bans.
#[tokio::test(start_paused = true)]
async fn a_control_plane_no_relay_was_read_to_the_end_of_is_read_again() {
    let w = world();
    (0..6).for_each(|n| w.channel(concord::random32(), &format!("c{n}"), false));
    // All that a live subscription is sent of what was there before it.
    w.relay.cap_results(1);
    w.relay.cut_short(2);
    let rt = w.open(Arc::default()).await;
    let channels = || rt.folded().unwrap().channels.len();
    assert!(channels() < 6);

    // What a bridge finds as it reads it again holds for them all.
    let started = tokio::time::Instant::now();
    let client = rt.client_for(w.community.clone(), Keys::generate());
    client.sync_control().await.unwrap();
    assert_eq!(channels(), 6);
    w.channel(concord::random32(), "new", false);
    eventually("the new channel", || channels() != 6).await;
    assert_eq!(channels(), 7);
    assert!(started.elapsed() < Duration::from_secs(20));

    // Nor does a read that finds less undo it, and otherwise time does what no bridge did.
    w.relay.cut_short(2);
    client.sync_control().await.unwrap();
    assert_eq!(channels(), 7);
    w.relay.cut_short(4);
    let rt = w.open(Arc::default()).await;
    let channels = || rt.folded().unwrap().channels.len();
    assert!(channels() < 7);
    tokio::time::sleep(Duration::from_secs(120)).await;
    assert_eq!(channels(), 7);
}

// ── Refoundings ─────────────────────────────────────────────────────────────

/// What a Refounding leaves a member holding at the new epoch, and the
/// rotation that carries it (CORD-06 §1: a 104-byte member blob per recipient).
struct Refounding {
    after: Membership,
}

/// The owner refounds `from` to its next epoch, with blobs for `recipients`.
fn refound(w: &World, from: &Membership, recipients: &[&Keys]) -> Refounding {
    refound_by(w, &w.owner, from, recipients, None)
}

/// `rotator` refounds `from`, citing the Grant it acts under unless the owner.
fn refound_by(w: &World, rotator: &Keys, from: &Membership, recipients: &[&Keys], vac: Option<concord::edition::Citation>) -> Refounding {
    use base64::Engine;
    use concord::derive::{base_rekey_group_key, control_signer_group_key, conversation_key, epoch_key_commitment};
    let (cid, next) = (from.id(), from.root_epoch + 1);
    let (new_root, new_control_root) = (concord::random32(), concord::random32());
    let control_pk = control_signer_group_key(&new_control_root, &cid, next).keys.public_key();
    let mut plain = vec![0u8; 32];
    plain.extend_from_slice(&next.to_be_bytes());
    plain.extend_from_slice(&new_root);
    plain.extend_from_slice(&control_pk.to_bytes());
    let plain = base64::engine::general_purpose::STANDARD.encode(plain);
    let owner = rotator.public_key().to_hex();
    let scope = concord::rekey::ROOT_SCOPE_HEX;
    let blobs: Vec<serde_json::Value> = recipients
        .iter()
        .map(|r| {
            let conv = conversation_key(rotator.secret_key(), &r.public_key());
            let locator = concord::rekey::my_locator(&owner, &r.public_key().to_hex(), scope, next).unwrap();
            json!({ "locator": locator, "wrapped": concord::nip44::encrypt_str(&conv, &plain).unwrap() })
        })
        .collect();
    let tags = vec![
        vec!["scope".to_string(), scope.to_string()],
        vec!["newepoch".into(), next.to_string()],
        vec!["prevepoch".into(), from.root_epoch.to_string()],
        vec!["prevcommit".into(), hex::encode(epoch_key_commitment(from.root_epoch, &from.root_key()))],
        vec!["chunk".into(), "1".into(), "1".into()],
    ];
    let tags = tags.into_iter().chain(vac.map(|c| c.to_tag())).collect();
    let ms = bridge::client::now_ms();
    let rumor = concord::rumor::Rumor::new(concord::kinds::REKEY, serde_json::Value::Array(blobs).to_string(), tags, &owner, Some(ms), None);
    let address: concord::stream::StreamKey = (&base_rekey_group_key(&from.root_key(), &cid, next)).into();
    w.relay.inject(concord::stream::seal_and_wrap(&rumor, concord::kinds::Plane::Rekey, &address, rotator, Default::default()).unwrap());

    // The owner's own view afterwards: the new root, and the staff key to it.
    let mut after = from.clone();
    for r in &mut after.held_roots {
        r.retired_at.get_or_insert(ms / 1000);
    }
    after.held_roots.insert(
        0,
        concord::community::HeldRoot { epoch: next, key: hex::encode(new_root), control_pk: Some(control_pk.to_hex()), retired_at: None, refounder: Some(owner) },
    );
    after.root = hex::encode(new_root);
    after.root_epoch = next;
    after.control_pk = Some(control_pk.to_hex());
    after.control_root = Some(hex::encode(new_control_root));
    Refounding { after }
}

#[tokio::test]
async fn a_kick_of_a_running_bridge_is_reported_and_only_that_one() {
    use concord::guestbook::MemberState;
    use concord::kinds::{self, Plane};
    let w = world();
    let general = concord::random32();
    w.channel(general, "general", false);
    let rt = w.open(Arc::default()).await;
    let kicked: Arc<Mutex<Vec<String>>> = Arc::default();
    let seen = kicked.clone();
    rt.set_on_kicked(Arc::new(move |id| seen.lock().unwrap().push(id)));

    let (a, b) = (Keys::generate(), Keys::generate());
    let ca = rt.client_for(w.community.clone(), a.clone());
    let cb = rt.client_for(w.community.clone(), b.clone());
    let (_, on_a) = inbox();
    let (_, on_b) = inbox();
    let _a = rt.attach("a", ca.clone(), ca.channel(&hex::encode(general)).unwrap(), on_a);
    let _b = rt.attach("b", cb.clone(), cb.channel(&hex::encode(general)).unwrap(), on_b);
    assert!(ca.ensure_joined(bridge::client::now_ms(), None).await.unwrap());
    assert!(cb.ensure_joined(bridge::client::now_ms(), None).await.unwrap());

    // The owner kicks A, after it joined.
    let tags = vec![vec!["p".to_string(), a.public_key().to_hex()]];
    let kick = concord::rumor::Rumor::new(kinds::KICK, String::new(), tags, &w.owner.public_key().to_hex(), Some(bridge::client::now_ms() + 1_000), None);
    w.relay.inject(concord::stream::seal_and_wrap(&kick, Plane::Guestbook, &w.community.current_guestbook_stream(), &w.owner, Default::default()).unwrap());
    eventually("A to be reported", || kicked.lock().unwrap().as_slice() == ["a"]).await;
    assert_eq!(cb.member_state(&b.public_key().to_hex()), Some(MemberState::Join));
}

#[tokio::test]
async fn a_communitys_bridges_share_one_reading_of_its_guestbook() {
    let w = world();
    let general = concord::random32();
    w.channel(general, "general", false);
    let rt = w.open(Arc::default()).await;
    let (a, b) = (Keys::generate(), Keys::generate());
    let ca = rt.client_for(w.community.clone(), a.clone());
    let cb = rt.client_for(w.community.clone(), b.clone());
    let (_, on_a) = inbox();
    let _a = rt.attach("a", ca.clone(), ca.channel(&hex::encode(general)).unwrap(), on_a);
    assert!(ca.ensure_joined(bridge::client::now_ms(), None).await.unwrap());
    eventually("the Guestbook read whole", || ca.guestbook_view().is_some()).await;
    // Read once for the community, not once per bridge.
    assert!(Arc::ptr_eq(&ca.guestbook_view().unwrap(), &cb.guestbook_view().unwrap()));
    // A bridge holding other roots, as one a Refounding left out does, reads its own.
    let mut elsewhere = w.community.clone();
    elsewhere.root = hex::encode(concord::random32());
    let cc = rt.client_for(elsewhere, Keys::generate());
    assert!(!Arc::ptr_eq(&ca.guestbook_view().unwrap(), &cc.guestbook_view().unwrap()));
    assert!(Arc::ptr_eq(&ca.guestbook_view().unwrap(), &cb.guestbook_view().unwrap()), "and the community's own reading stays");
}

#[tokio::test]
async fn a_refounding_while_running_moves_each_kept_bridge_and_the_shared_fold_and_pauses_the_one_left_out() {
    let w = world();
    let general = concord::random32();
    w.channel(general, "general", false);
    let rt = w.open(Arc::default()).await;
    let excluded: Arc<Mutex<Vec<String>>> = Arc::default();
    let seen = excluded.clone();
    rt.set_on_excluded(Arc::new(move |id| seen.lock().unwrap().push(id)));

    let (kept, dropped) = (Keys::generate(), Keys::generate());
    let ca = rt.client_for(w.community.clone(), kept.clone());
    let cb = rt.client_for(w.community.clone(), dropped.clone());
    let (got, on_a) = inbox();
    let (_, on_b) = inbox();
    let a = rt.attach("a", ca.clone(), ca.channel(&hex::encode(general)).unwrap(), on_a);
    let _b = rt.attach("b", cb.clone(), cb.channel(&hex::encode(general)).unwrap(), on_b);
    eventually("the chat REQ", || w.relay.open_subscriptions() == 2).await;

    // The owner refounds, keeping A and leaving B out.
    let r = refound(&w, &w.community, &[&kept]);
    eventually("A to take the new root", || ca.community().root_epoch == 1).await;
    eventually("B to be reported", || excluded.lock().unwrap().as_slice() == ["b"]).await;
    assert_eq!(cb.community().root_epoch, 0, "B holds no key to the new root");
    eventually("A's view to move to the new root's stream", || a.channel().is_some_and(|c| c.current().epoch == 1)).await;

    // The shared fold follows the new epoch's Control Plane live: a channel
    // made there after the Refounding appears.
    let after = concord::random32();
    let rumor = build_channel_edition(&after, &json!({ "name": "after", "private": false }), &EditionMeta::first(&w.owner.public_key().to_hex(), None)).unwrap();
    w.relay.inject(seal_edition(&rumor, &r.after.control_write_stream().unwrap(), &w.owner).unwrap());
    eventually("the new epoch's edition to fold", || ca.channel(&hex::encode(after)).is_some()).await;

    // And A hears what's posted at the new root.
    tokio::time::sleep(RESUBSCRIBE_SETTLE * 2).await;
    let general_now = ca.channel(&hex::encode(general)).unwrap();
    ca.send_chat(&general_now, SendChat::message(&Keys::generate(), "after the refounding")).await.unwrap();
    heard(&got, 1).await;
    assert_eq!(got.lock().unwrap()[0].epoch, 1);
}

/// A relay that keeps whole reads waiting for their answer.
struct SlowRelay {
    relay: MemoryRelay,
    /// How many of them, from now on.
    kept: std::sync::atomic::AtomicUsize,
    answer: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl RelayLike for SlowRelay {
    async fn query(&self, filters: Vec<Filter>) -> anyhow::Result<Vec<Event>> {
        self.relay.query(filters).await
    }
    async fn query_settled(&self, filters: Vec<Filter>) -> anyhow::Result<Read> {
        self.relay.query_settled(filters).await
    }
    async fn query_all(&self, filter: Filter) -> anyhow::Result<Read> {
        use std::sync::atomic::Ordering::SeqCst;
        let read = self.relay.query_all(filter).await;
        if self.kept.fetch_update(SeqCst, SeqCst, |n| n.checked_sub(1)).is_ok() {
            self.answer.notified().await;
        }
        read
    }
    async fn publish(&self, event: &Event) -> anyhow::Result<()> {
        self.relay.publish(event).await
    }
    fn subscribe(&self, filters: Vec<Filter>) -> bridge::relays::Subscription {
        self.relay.subscribe(filters)
    }
}

/// A plane is read again whenever a read of it was cut short, which can take a minute.
#[tokio::test]
async fn a_slow_reading_of_an_older_root_does_not_undo_a_refounding() {
    let w = world();
    w.channel(concord::random32(), "general", false);
    let relay = Arc::new(SlowRelay { relay: w.relay.clone(), kept: 0.into(), answer: Default::default() });
    let rt = CommunityRuntime::open(w.community.clone(), relay.clone(), None).await.unwrap();
    // One bridge follows the Refounding, the other's client is yet to.
    let behind = rt.client_for(w.community.clone(), Keys::generate());
    let r = refound(&w, &w.community, &[]);
    let after = concord::random32();
    let rumor = build_channel_edition(&after, &json!({ "name": "after", "private": false }), &EditionMeta::first(&w.owner.public_key().to_hex(), None)).unwrap();
    w.relay.inject(seal_edition(&rumor, &r.after.control_write_stream().unwrap(), &w.owner).unwrap());

    relay.kept.store(2, std::sync::atomic::Ordering::SeqCst);
    let refounding = async {
        assert!(rt.adopt_base(&r.after).await.unwrap());
        assert!(rt.folded().unwrap().channels.contains_key(&hex::encode(after)));
        relay.answer.notify_waiters();
    };
    let (folded, ()) = tokio::join!(behind.sync_control(), refounding);
    assert!(folded.unwrap().channels.contains_key(&hex::encode(after)));
    assert!(rt.folded().unwrap().channels.contains_key(&hex::encode(after)));
}

#[tokio::test]
async fn a_start_walks_every_refounding_since_the_invite_and_hands_the_fold_the_newest_root() {
    let w = world();
    let general = concord::random32();
    w.channel(general, "general", false);
    let rt = w.open(Arc::default()).await;
    let bridge = Keys::generate();
    let first = refound(&w, &w.community, &[&bridge]);
    let second = refound(&w, &first.after, &[&bridge]);

    let folded = rt.folded().unwrap();
    let intake = bridge::key_intake::intake_base_rotations(rt.relays().as_ref(), &bridge, &w.community, &folded).await;
    assert_eq!((intake.adopted, intake.excluded), (Some(2), None));
    assert_eq!(intake.community.root, second.after.root);
    assert!(rt.adopt_base(&intake.community).await.unwrap());
    assert!(!rt.adopt_base(&w.community).await.unwrap(), "never back to an older root");

    // An identity with no blob there takes nothing from them.
    let stranger = Keys::generate();
    let other = bridge::key_intake::intake_base_rotations(rt.relays().as_ref(), &stranger, &w.community, &folded).await;
    assert_eq!(other.adopted, None);
}

#[tokio::test]
async fn a_start_heals_down_to_a_lower_sibling_of_the_epoch_held_and_the_fold_takes_it() {
    use concord::roles::{MemberGrant, Role, RoleScope, perm};
    let w = world();
    let general = concord::random32();
    w.channel(general, "general", false);
    let rt = w.open(Arc::default()).await;
    let bridge = Keys::generate();
    // A moderator holds Ban by a Grant the fold stands behind, as its rotation cites.
    let moderator = Keys::generate();
    let mod_hex = moderator.public_key().to_hex();
    let mut folded = (*rt.folded().unwrap()).clone();
    let role_id = hex::encode(concord::random32());
    folded.roster.roles.push(Role::new(&role_id, "Mods", 1, perm::BAN, RoleScope::Server));
    folded.roster.grants.push(MemberGrant { member: mod_hex.clone(), role_ids: vec![role_id], control_wrap: None });
    let eid = concord::derive::grant_locator(&w.community.id(), &concord::hex32(&mod_hex).unwrap());
    folded.heads.insert(hex::encode(eid), concord::edition::Head { version: 1, hash: [7; 32] });
    let vac = concord::edition::Citation { entity_id: eid, version: 1, edition_hash: [7; 32] };

    // The owner and the moderator refound at once; the bridge took the higher root first.
    let x = refound(&w, &w.community, &[&bridge]).after;
    let y = refound_by(&w, &moderator, &w.community, &[&bridge, &w.owner], Some(vac)).after;
    let (lower, higher) = if x.root < y.root { (x, y) } else { (y, x) };
    assert!(rt.adopt_base(&higher).await.unwrap());

    let intake = bridge::key_intake::intake_base_rotations(rt.relays().as_ref(), &bridge, &higher, &folded).await;
    assert_eq!((intake.adopted, intake.excluded), (Some(1), None));
    assert_eq!(intake.community.root, lower.root, "converged on the lower sibling (CORD-06 §3)");
    assert!(rt.adopt_base(&intake.community).await.unwrap(), "the shared fold takes the lower root at the same epoch");
    assert!(!rt.adopt_base(&higher).await.unwrap(), "and never goes back up");
}

#[tokio::test]
async fn starts_in_one_community_share_a_fetch_of_its_refoundings_and_each_opens_only_its_own_blob() {
    let w = world();
    let general = concord::random32();
    w.channel(general, "general", false);
    let rt = w.open(Arc::default()).await;
    let (a, b, stranger) = (Keys::generate(), Keys::generate(), Keys::generate());
    let r = refound(&w, &w.community, &[&a, &b]);
    let folded = rt.folded().unwrap();

    let before = w.relay.queries();
    let ia = rt.intake_base_rotations(&a, &w.community, &folded).await;
    let after_first = w.relay.queries();
    let ib = rt.intake_base_rotations(&b, &w.community, &folded).await;
    let is = rt.intake_base_rotations(&stranger, &w.community, &folded).await;
    assert_eq!((ia.adopted, ib.adopted), (Some(1), Some(1)));
    assert_eq!((ia.community.root.as_str(), ib.community.root.as_str()), (r.after.root.as_str(), r.after.root.as_str()));
    assert_eq!(is.adopted, None, "a shared fetch hands nobody a key: each opens its own blob");
    assert_eq!(w.relay.queries(), after_first, "the later starts asked the relays nothing");
    assert!(after_first > before);
}

/// An unanchored root is refused when an invite is accepted (the portal's
/// wizard), not when a persisted join starts: communities imported before the
/// owner signed genesis metadata have exactly this plane, and genuine roots.
#[tokio::test]
async fn a_persisted_join_starts_on_a_root_no_owner_anchor_opens_under() {
    let w = world();
    // The same Community's identity paired with a root of someone else's, whose
    // plane holds a metadata edition that someone signed.
    let forger = Keys::generate();
    let mut forged = w.community.clone();
    forged.root = hex::encode(concord::random32());
    forged.held_roots[0].key = forged.root.clone();
    let meta = build_metadata_edition(&forged.id(), &json!({ "name": "Test" }), &EditionMeta::first(&forger.public_key().to_hex(), None)).unwrap();
    w.relay.inject(seal_edition(&meta, &forged.control_write_stream().unwrap(), &forger).unwrap());
    let rt = CommunityRuntime::open(forged, Arc::new(w.relay.clone()), None).await.expect("a persisted join opens");
    assert!(rt.folded().is_some());
}

/// Bridges share a bot, so its deliveries hold keys for every channel it was
/// let into; a bridge takes only its own.
#[tokio::test]
async fn a_shared_bots_other_private_keys_are_not_kept_and_it_leaves_once() {
    let w = world();
    let (mine, theirs) = (hex::encode(concord::random32()), hex::encode(concord::random32()));
    let key = |id: &str| PrivateChannelKey { id: id.into(), key: "ab".repeat(32), epoch: 1, name: String::new(), priors: vec![] };
    let mut taken = w.community.clone();
    taken.private_channels = vec![key(&mine), key(&theirs)];
    let ids = |m: Membership| m.private_channels.into_iter().map(|c| c.id).collect::<Vec<_>>();
    assert_eq!(ids(bridge::key_intake::only_for(&w.community, taken.clone(), &mine)), std::slice::from_ref(&mine));
    let mut held = w.community.clone();
    held.private_channels = vec![key(&theirs)];
    assert_eq!(ids(bridge::key_intake::only_for(&held, taken, &mine)), [mine, theirs], "what the invite itself carried stays");

    w.channel(concord::random32(), "general", false);
    let rt = w.open(Arc::default()).await;
    let bot = Keys::generate();
    let client = rt.client_for(w.community.clone(), bot.clone());
    assert!(client.ensure_joined(bridge::client::now_ms(), None).await.unwrap());
    assert!(client.leave(bridge::client::now_ms() + 1, &bot).await.unwrap());
    assert!(!client.leave(bridge::client::now_ms() + 2, &bot).await.unwrap(), "already gone");
    assert!(client.ensure_joined(bridge::client::now_ms() + 3, None).await.unwrap(), "a later link joins again");
}
