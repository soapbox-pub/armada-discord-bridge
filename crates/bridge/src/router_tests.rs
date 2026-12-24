//! Router tests: a real Concord client over an in-memory relay, with Discord,
//! Blossom and the GIF prober faked at their ports.

use std::collections::{BTreeMap, HashMap};

use concord::community::Membership;
use concord::control::{FoldedChannel, FoldedControl};
use concord::roles::{MemberGrant, Role, RoleScope, perm};
use concord::rumor::Rumor;
use concord::stream::{Opened, StreamKey, open_wrap};
use nostr::prelude::{Event, Kind};
use sha2::{Digest, Sha256};

use super::*;
use crate::blossom::Uploaded;
use crate::net::ProbeResult;
use crate::relays::MemoryRelay;
use crate::store::MemoryMappingStore;

const MASTER: &str = "abababababababababababababababababababababababababababababababab";
const USER: &str = "80351110224678912";

#[derive(Default)]
struct FakeWebhooks {
    sent: Mutex<Vec<WebhookMessage>>,
    deleted: Mutex<Vec<String>>,
    edited: Mutex<Vec<(String, String)>>,
    reactions: Mutex<Vec<(String, String)>>,
    unreacted: Mutex<Vec<(String, String)>>,
    /// The server's own emoji, by name.
    emoji: Mutex<HashMap<String, NativeEmoji>>,
    /// Channels' names, by id.
    channels: Mutex<HashMap<String, String>>,
    typing: AtomicUsize,
    seq: AtomicUsize,
}

#[async_trait]
impl WebhookSender for FakeWebhooks {
    async fn send(&self, _: &ChannelLink, message: WebhookMessage) -> anyhow::Result<String> {
        self.sent.lock().unwrap().push(message);
        Ok((9000 + self.seq.fetch_add(1, Ordering::SeqCst)).to_string())
    }
    async fn delete(&self, _: &ChannelLink, id: &str) -> anyhow::Result<()> {
        self.deleted.lock().unwrap().push(id.into());
        Ok(())
    }
    async fn edit(&self, _: &ChannelLink, id: &str, content: &str) -> anyhow::Result<()> {
        self.edited.lock().unwrap().push((id.into(), content.into()));
        Ok(())
    }
    async fn react(&self, _: &ChannelLink, id: &str, emoji: &str) -> anyhow::Result<()> {
        self.reactions.lock().unwrap().push((id.into(), emoji.into()));
        Ok(())
    }
    async fn unreact(&self, _: &ChannelLink, id: &str, emoji: &str) -> anyhow::Result<()> {
        self.unreacted.lock().unwrap().push((id.into(), emoji.into()));
        Ok(())
    }
    async fn send_typing(&self, _: &ChannelLink) -> anyhow::Result<()> {
        self.typing.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    async fn content(&self, _: &ChannelLink, id: &str) -> anyhow::Result<Option<String>> {
        if let Some((_, content)) = self.edited.lock().unwrap().iter().rev().find(|(edited, _)| edited == id) {
            return Ok(Some(content.clone()));
        }
        let index = id.parse::<usize>().ok().and_then(|n| n.checked_sub(9000));
        Ok(index.and_then(|i| self.sent.lock().unwrap().get(i).map(|m| m.content.clone())))
    }
    fn server_emoji(&self, _: &ChannelLink, name: &str) -> Option<NativeEmoji> {
        self.emoji.lock().unwrap().get(name).cloned()
    }
    fn channel_name(&self, id: &str) -> Option<String> {
        self.channels.lock().unwrap().get(id).cloned()
    }
}

/// Blobs by URL; uploads land at `https://blossom.example/<sha256>`.
#[derive(Default)]
struct FakeBlobs {
    blobs: Mutex<HashMap<String, (Vec<u8>, String)>>,
    uploads: Mutex<Vec<(Vec<u8>, String)>>,
    downloads: AtomicUsize,
}

#[async_trait]
impl BlobPort for FakeBlobs {
    async fn download(&self, url: &str, max_bytes: usize) -> anyhow::Result<(Vec<u8>, String)> {
        self.downloads.fetch_add(1, Ordering::SeqCst);
        let blob = self.blobs.lock().unwrap().get(url).cloned().ok_or_else(|| anyhow::anyhow!("404 {url}"))?;
        anyhow::ensure!(blob.0.len() <= max_bytes, "over cap");
        Ok(blob)
    }
    async fn upload(&self, data: &[u8], mime: &str, _: &Keys) -> anyhow::Result<Uploaded> {
        self.uploads.lock().unwrap().push((data.to_vec(), mime.into()));
        let sha256 = hex::encode(Sha256::digest(data));
        Ok(Uploaded { url: format!("https://blossom.example/{sha256}"), sha256 })
    }
}

struct NoProbe;

#[async_trait]
impl Prober for NoProbe {
    async fn probe(&self, _: &str) -> Option<ProbeResult> {
        None
    }
}

struct Harness {
    relay: MemoryRelay,
    client: Arc<ConcordClient>,
    channel: ChannelView,
    store: Arc<MemoryMappingStore>,
    webhooks: Arc<FakeWebhooks>,
    blobs: Arc<FakeBlobs>,
    puppets: PuppetCache,
    link: ChannelLink,
    router: BridgeRouter,
}

fn folded(owner: &str, channel_id: &str) -> FoldedControl {
    let channel = FoldedChannel {
        channel_id_hex: channel_id.into(),
        name: "general".into(),
        private: false,
        deleted: false,
        ..Default::default()
    };
    FoldedControl { owner: owner.into(), channels: BTreeMap::from([(channel_id.to_owned(), channel)]), ..Default::default() }
}

fn harness_with(configure: impl FnOnce(&mut RouterOptions, &Arc<FakeBlobs>)) -> Harness {
    let owner = Keys::generate();
    let membership = Membership::mint("Test", &owner.public_key().to_hex(), vec!["wss://relay.example".into()], 0);
    let channel_id = hex::encode([7u8; 32]);
    let relay = MemoryRelay::new();
    let client = ConcordClient::new(membership.clone(), Arc::new(relay.clone()), Keys::generate());
    client.set_folded(folded(&membership.owner, &channel_id));
    let channel = client.channel(&channel_id).expect("public channel derives from the root");
    let store = Arc::new(MemoryMappingStore::default());
    let webhooks = Arc::new(FakeWebhooks::default());
    let blobs = Arc::new(FakeBlobs::default());
    let mut options = RouterOptions { prober: Arc::new(NoProbe), ..Default::default() };
    configure(&mut options, &blobs);
    let link = ChannelLink {
        discord_guild_id: "g1".into(),
        discord_channel_id: "c1".into(),
        community_id: membership.community_id.clone(),
        concord_channel_id_hex: channel_id,
        enabled: true,
    };
    let self_ids = SelfIds { application_id: "app1".into(), webhook_ids: Arc::new(RwLock::new(HashSet::from(["wh1".to_owned()]))) };
    let router = BridgeRouter::new(
        client.clone(),
        PuppetCache::new(MASTER),
        store.clone(),
        webhooks.clone(),
        Arc::new(crate::profiles::Kind0ProfileResolver::new(Arc::new(relay.clone()))),
        self_ids,
        options,
    );
    Harness { relay, client, channel, store, webhooks, blobs, puppets: PuppetCache::new(MASTER), link, router }
}

fn harness() -> Harness {
    harness_with(|_, _| {})
}

fn with_blobs() -> Harness {
    harness_with(|o, blobs| o.blobs = Some(blobs.clone() as Arc<dyn BlobPort>))
}

fn discord_msg() -> DiscordInboundMessage {
    DiscordInboundMessage {
        id: "111222333".into(),
        channel_id: "c1".into(),
        guild_id: "g1".into(),
        author: DiscordUserRef { id: USER.into(), display: "mk".into(), avatar_url: None, bot: false },
        content: "hello armada".into(),
        ..Default::default()
    }
}

impl Harness {
    /// Every chat rumor published into the channel, opened, oldest first.
    fn chats(&self) -> Vec<Opened> {
        let key: StreamKey = (&self.channel.current().key).into();
        self.relay
            .published()
            .iter()
            .filter(|e| e.pubkey == key.pk && e.kind == Kind::Custom(kinds::WRAP))
            .map(|e| open_wrap(e, &key).unwrap())
            .collect()
    }

    fn published_of_kind(&self, kind: u16) -> Vec<Event> {
        self.relay.published().into_iter().filter(|e| e.kind == Kind::Custom(kind)).collect()
    }

    /// Read the Guestbook whole, as a start does, keeping the harness's fold.
    async fn read_guestbook(&self) {
        let fold = (*self.client.folded().unwrap()).clone();
        self.client.sync_control().await.unwrap();
        self.client.set_folded(fold);
    }

    /// Every Guestbook rumor published at the live epoch, of `kind`, oldest first.
    fn guestbook_of_kind(&self, kind: u16) -> Vec<Rumor> {
        let gb: StreamKey = self.client.community().current_guestbook_stream();
        self.relay
            .published()
            .iter()
            .filter(|e| e.pubkey == gb.pk)
            .map(|e| concord::stream::open_plane_wrap(e, &gb, concord::kinds::Plane::Guestbook).unwrap().rumor)
            .filter(|r| r.kind == kind)
            .collect()
    }

    /// A member's rumor in this channel, as the subscription would deliver it.
    fn chat(&self, author: &Keys, kind: u16, content: &str, extra: Vec<Vec<String>>) -> OpenedChat {
        let mut tags = concord::stream::channel_binding_tags(&self.channel.id_hex, 0);
        tags.extend(extra);
        let rumor = Rumor::new(kind, content, tags, &author.public_key().to_hex(), Some(now_ms()), None);
        OpenedChat { ms: rumor.created_at * 1000, rumor, channel_id_hex: self.channel.id_hex.clone(), epoch: 0, writer_epoch: None }
    }

    fn rows(&self) -> Vec<MessageMappingRow> {
        self.store.rows.lock().unwrap().clone()
    }

    fn sent(&self) -> Vec<WebhookMessage> {
        self.webhooks.sent.lock().unwrap().clone()
    }

    /// Make `member` a MANAGE_MESSAGES moderator in the fold, with a Grant
    /// head their actions can cite. Returns the `vac` tag they act under.
    fn promote(&self, member: &Keys) -> Vec<String> {
        let mut f = (*self.client.folded().unwrap()).clone();
        let role_id = hex::encode([9u8; 32]);
        f.roster.roles.push(Role::new(&role_id, "Mod", 2, perm::MANAGE_MESSAGES, RoleScope::Server));
        f.roster.grants.push(MemberGrant { member: member.public_key().to_hex(), role_ids: vec![role_id], control_wrap: None });
        let eid = concord::derive::grant_locator(&self.client.community().id(), &member.public_key().to_bytes());
        f.heads.insert(hex::encode(eid), concord::edition::Head { version: 1, hash: [0x42; 32] });
        self.client.set_folded(f);
        concord::edition::Citation { entity_id: eid, version: 1, edition_hash: [0x42; 32] }.to_tag()
    }

    fn ban(&self, pk: &str) {
        let mut f = (*self.client.folded().unwrap()).clone();
        f.banned.insert(pk.into());
        self.client.set_folded(f);
    }
}

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| (*x).to_owned()).collect()
}

// ── Discord -> Concord ──────────────────────────────────────────────────────

#[tokio::test]
async fn bridges_a_discord_message_as_a_puppet_rumor_with_proxy_tag_and_mapping() {
    let h = harness();
    let rumor_id = h.router.on_discord_message(discord_msg(), &h.link).await.unwrap().expect("bridged");
    let chats = h.chats();
    assert_eq!(chats.len(), 1);
    let opened = &chats[0];
    assert_eq!(opened.rumor.content, "hello armada");
    assert_eq!(opened.author(), h.puppets.get(USER).unwrap().pk);
    assert!(opened.rumor.tags.contains(&s(&["proxy", "https://discord.com/channels/g1/c1/111222333", "web"])));
    let rows = h.rows();
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0].discord_message_id.as_str(), rows[0].concord_rumor_id.as_str(), rows[0].origin), ("111222333", rumor_id.as_str(), Origin::Discord));
}

#[tokio::test]
async fn swaps_a_gif_picker_link_for_its_media_and_tags_exactly_that_url() {
    let h = harness();
    let page = "https://klipy.com/gifs/monday-again-1";
    let msg = DiscordInboundMessage {
        content: page.into(),
        embeds: vec![EmbedIn { url: Some(page.into()), media_url: Some("https://static.klipy.com/monday.gif".into()) }],
        ..discord_msg()
    };
    h.router.on_discord_message(msg, &h.link).await.unwrap();
    let opened = &h.chats()[0];
    assert_eq!(opened.rumor.content, "https://static.klipy.com/monday.gif");
    let imeta = opened.rumor.tags.iter().find(|t| t[0] == "imeta").unwrap();
    assert_eq!(imeta, &s(&["imeta", "url https://static.klipy.com/monday.gif", "m image/gif"]));

    // Prose containing a link is left alone, and untagged: a tag naming a URL
    // the content does not contain is an orphan Armada appends a second embed for.
    let prose = DiscordInboundMessage {
        id: "111222334".into(),
        content: "look at https://klipy.com/gifs/x".into(),
        embeds: vec![EmbedIn { url: Some("https://klipy.com/gifs/x".into()), media_url: Some("https://static.klipy.com/x.gif".into()) }],
        ..discord_msg()
    };
    h.router.on_discord_message(prose, &h.link).await.unwrap();
    let last = h.chats().pop().unwrap();
    assert_eq!(last.rumor.content, "look at https://klipy.com/gifs/x");
    assert!(!last.rumor.tags.iter().any(|t| t[0] == "imeta"));
}

#[tokio::test]
async fn skips_own_webhooks_own_application_other_bots_and_disabled_links() {
    let h = harness();
    let cases = [
        DiscordInboundMessage { webhook_id: Some("wh1".into()), ..discord_msg() },
        DiscordInboundMessage { application_id: Some("app1".into()), ..discord_msg() },
        DiscordInboundMessage { author: DiscordUserRef { bot: true, ..discord_msg().author }, ..discord_msg() },
    ];
    for msg in cases {
        assert_eq!(h.router.on_discord_message(msg, &h.link).await.unwrap(), None);
    }
    let disabled = ChannelLink { enabled: false, ..h.link.clone() };
    assert_eq!(h.router.on_discord_message(discord_msg(), &disabled).await.unwrap(), None);
    assert!(h.chats().is_empty());
}

#[tokio::test]
async fn names_the_puppet_by_its_own_nickname_with_its_avatar_once_and_again_when_it_changes() {
    let h = with_blobs();
    h.read_guestbook().await;
    let avatar = format!("https://cdn.discordapp.com/avatars/{USER}/abc.png");
    let image = b"\x89PNG the avatar".to_vec();
    h.blobs.blobs.lock().unwrap().insert(format!("{avatar}?size=256"), (image.clone(), "image/png".into()));
    let author = DiscordUserRef { avatar_url: Some(avatar), ..discord_msg().author };
    h.router.on_discord_message(DiscordInboundMessage { author: author.clone(), ..discord_msg() }, &h.link).await.unwrap();
    h.router.on_discord_message(DiscordInboundMessage { id: "2".into(), author: author.clone(), ..discord_msg() }, &h.link).await.unwrap();
    assert!(h.published_of_kind(0).is_empty(), "nothing about the person is published outside the community");
    let named = h.guestbook_of_kind(kinds::NICKNAME);
    assert_eq!(named.len(), 1);
    let puppet = h.puppets.get(USER).unwrap().pk;
    assert_eq!((named[0].content.as_str(), named[0].pubkey.as_str(), named[0].tag_value("p")), ("mk", puppet.as_str(), Some(puppet.as_str())));
    let picture = Picture::read(&named[0].tags).unwrap().expect("the avatar rides it");
    let (blob, _) = h.blobs.uploads.lock().unwrap()[0].clone();
    assert_eq!(picture.open(&blob), Some(image), "encrypted as a Community's icon is");
    assert_eq!(h.client.guestbook_view().unwrap().pictures.get(&puppet), Some(&picture));

    let renamed = DiscordInboundMessage { id: "3".into(), author: DiscordUserRef { display: "mk2".into(), ..author }, ..discord_msg() };
    h.router.on_discord_message(renamed, &h.link).await.unwrap();
    let named = h.guestbook_of_kind(kinds::NICKNAME);
    assert_eq!(named.len(), 2);
    assert_eq!(named[1].content, "mk2");
    assert_eq!(Picture::read(&named[1].tags), Ok(Some(picture)), "the picture rides the rename");
    assert_eq!(h.blobs.uploads.lock().unwrap().len(), 1, "and isn't put up again");
}

#[tokio::test]
async fn names_a_puppet_whose_avatar_wont_fetch_all_the_same() {
    let h = with_blobs();
    h.read_guestbook().await;
    let author = DiscordUserRef { avatar_url: Some("https://cdn.discordapp.com/avatars/1/gone.png".into()), ..discord_msg().author };
    h.router.on_discord_message(DiscordInboundMessage { author, ..discord_msg() }, &h.link).await.unwrap();
    let named = h.guestbook_of_kind(kinds::NICKNAME);
    assert_eq!(named.len(), 1);
    assert_eq!((named[0].content.as_str(), Picture::read(&named[0].tags)), ("mk", Ok(None)));
}

#[tokio::test]
async fn a_message_read_back_from_history_names_only_whom_nothing_names() {
    let h = harness();
    h.read_guestbook().await;
    let say = |id: &str, display: &str, ms: Option<u64>| {
        let author = DiscordUserRef { display: display.into(), ..discord_msg().author };
        h.router.on_discord_message(DiscordInboundMessage { id: id.into(), author, timestamp_ms: ms, ..discord_msg() }, &h.link)
    };
    say("1", "account name", Some(now_ms() - 60_000)).await.unwrap();
    say("2", "server name", None).await.unwrap();
    say("3", "account name", Some(now_ms() - 60_000)).await.unwrap();
    let names: Vec<_> = h.guestbook_of_kind(kinds::NICKNAME).into_iter().map(|named| named.content).collect();
    assert_eq!(names, ["account name", "server name"]);
}

#[tokio::test]
async fn publishes_one_guestbook_join_per_puppet() {
    let h = harness();
    h.router.on_discord_message(discord_msg(), &h.link).await.unwrap();
    h.router.on_discord_message(DiscordInboundMessage { id: "2".into(), ..discord_msg() }, &h.link).await.unwrap();
    assert_eq!(h.guestbook_of_kind(kinds::JOIN_LEAVE).len(), 1);
}

#[tokio::test]
async fn refuses_to_publish_for_a_banned_puppet() {
    let h = harness();
    h.ban(&h.puppets.get(USER).unwrap().pk);
    assert_eq!(h.router.on_discord_message(discord_msg(), &h.link).await.unwrap(), None, "refused before anything is sent");
    assert!(h.chats().is_empty());
}

// ── Concord -> Discord ──────────────────────────────────────────────────────

#[tokio::test]
async fn names_a_member_by_the_nickname_they_go_by_in_the_community() {
    let h = harness();
    let alice = Keys::generate();
    let a = alice.public_key().to_hex();
    let gb: StreamKey = h.client.community().current_guestbook_stream();
    let nick = Rumor::new(kinds::NICKNAME, "Al", vec![vec!["p".to_string(), a.clone()]], &a, Some(now_ms() - 1_000), None);
    h.relay.inject(concord::stream::seal_and_wrap(&nick, concord::kinds::Plane::Guestbook, &gb, &alice, Default::default()).unwrap());
    // Read the Guestbook as a start does, and keep the harness's fold.
    let fold = (*h.client.folded().unwrap()).clone();
    h.client.sync_control().await.unwrap();
    h.client.set_folded(fold);

    h.router.on_concord_chat(&h.chat(&alice, kinds::MESSAGE, "hello", vec![]), &h.link).await.unwrap();
    assert_eq!(h.sent()[0].username, "Al");
}

#[tokio::test]
async fn mirrors_a_member_message_through_the_webhook_with_a_mapping_row() {
    let h = harness();
    let alice = Keys::generate();
    let chat = h.chat(&alice, kinds::MESSAGE, "hello discord", vec![]);
    let ids = h.router.on_concord_chat(&chat, &h.link).await.unwrap();
    assert_eq!(ids.len(), 1);
    let sent = h.sent();
    assert_eq!(sent[0].content, "hello discord");
    assert_eq!(sent[0].username, fallback_profile(&alice.public_key().to_hex()).name);
    let rows = h.rows();
    assert_eq!((rows[0].origin, rows[0].concord_rumor_id.as_str(), rows[0].part_index), (Origin::Concord, chat.rumor_id(), 0));
    // Mapped now, so a relay echo is not mirrored twice.
    assert!(h.router.on_concord_chat(&chat, &h.link).await.unwrap().is_empty());
}

#[tokio::test]
async fn splits_long_messages_and_caps_the_fan_out() {
    let h = harness();
    let alice = Keys::generate();
    let two = h.chat(&alice, kinds::MESSAGE, &"word ".repeat(600), vec![]);
    assert_eq!(h.router.on_concord_chat(&two, &h.link).await.unwrap().len(), 2);
    assert_eq!(h.rows().iter().map(|r| r.part_index).collect::<Vec<_>>(), [0, 1]);

    let flood = h.chat(&alice, kinds::MESSAGE, &"x".repeat(30_000), vec![]);
    let ids = h.router.on_concord_chat(&flood, &h.link).await.unwrap();
    assert_eq!(ids.len(), MAX_DISCORD_PARTS);
    let last = h.sent().pop().unwrap();
    assert!(last.content.ends_with("… 5 more parts not mirrored"), "{}", &last.content[last.content.len() - 40..]);
    assert!(last.content.encode_utf16().count() <= DISCORD_MAX_CHARS);
}

#[tokio::test]
async fn never_echoes_proxied_puppet_banned_or_primary_rumors() {
    let h = harness();
    let alice = Keys::generate();
    let proxied = h.chat(&alice, kinds::MESSAGE, "x", vec![proxy_tag("g", "c", "m")]);
    let puppet = h.router.puppets.get(USER).unwrap();
    let from_puppet = h.chat(&puppet.keys, kinds::MESSAGE, "x", vec![]);
    let from_primary = h.chat(h.client.primary(), kinds::MESSAGE, "x", vec![]);
    let bob = Keys::generate();
    h.ban(&bob.public_key().to_hex());
    let from_banned = h.chat(&bob, kinds::MESSAGE, "x", vec![]);
    for chat in [proxied, from_puppet, from_primary, from_banned] {
        assert!(h.router.on_concord_chat(&chat, &h.link).await.unwrap().is_empty());
    }
    assert!(h.sent().is_empty());
}

// ── Roles v2: what Armada holds or collapses stays there ───────────────────

impl Harness {
    /// Switch the fold to the ranked Roster (CORD-04 §2) with Armada's default `@everyone`.
    fn rank(&self) {
        let mut f = (*self.client.folded().unwrap()).clone();
        f.ranked = true;
        f.roster.everyone = Some(perm::EVERYONE_DEFAULT);
        self.client.set_folded(f);
    }

    /// Make the bridged channel read-only: `@everyone` denied Send Messages and a
    /// Writers ledger at writer epoch 1, whose writer key and certifier are returned.
    fn restrict(&self) -> (Keys, Keys) {
        use concord::writers::{Spell, empty_ledger, ledger_appended};
        self.rank();
        let mut f = (*self.client.folded().unwrap()).clone();
        let chan = self.channel.id_hex.clone();
        f.roster.overwrites.push(Overwrite { scope: chan.clone(), target: OverwriteTarget::Everyone, allow: 0, deny: perm::SEND_MESSAGES });
        let (writer, certifier) = (Keys::generate(), Keys::generate());
        let spell = Spell::Writer { epoch: 1, pk: writer.public_key().to_hex(), root: 0, by: f.owner.clone(), certifier: Some(certifier.public_key().to_hex()) };
        f.writers.insert(chan.clone(), ledger_appended(&empty_ledger(&chan), now_ms() - 60_000, spell).unwrap());
        self.client.set_folded(f);
        (writer, certifier)
    }
}

use concord::roles::{Overwrite, OverwriteTarget};

#[tokio::test]
async fn a_read_only_armada_channel_takes_nothing_from_puppets() {
    let h = harness();
    h.restrict();
    assert_eq!(h.router.on_discord_message(discord_msg(), &h.link).await.unwrap(), None);
    assert!(h.chats().is_empty(), "a puppet post would be held from every Armada reader");
    // The Discord channel is told once why, not left talking into nothing.
    assert_eq!(h.router.on_discord_message(discord_msg(), &h.link).await.unwrap(), None);
    let sent = h.webhooks.sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].content.contains("read-only"), "{}", sent[0].content);
    h.router.on_discord_typing(USER, &h.link).await.unwrap();
    assert!(h.published_of_kind(kinds::WRAP_EPHEMERAL).is_empty(), "nor does its typing go out");
}

#[tokio::test]
async fn a_read_only_channel_mirrors_only_what_its_ledger_stands_behind() {
    let h = harness();
    let (writer, certifier) = h.restrict();
    let cid = h.client.community().id();
    let chan = concord::hex32(&h.channel.id_hex).unwrap();

    // Someone posting at the read address while it is closed: held on Armada.
    let stray = h.chat(&Keys::generate(), kinds::MESSAGE, "let me in", vec![]);
    assert!(h.router.on_concord_chat(&stray, &h.link).await.unwrap().is_empty());

    // A certified writer posting at the writer address stands, and is read
    // from that address under the channel's read key.
    let alice = Keys::generate();
    let cert = concord::writers::sign_writer_cert(certifier.secret_key(), &concord::writers::cert_digest(&cid, &chan, 1, &alice.public_key().to_bytes()));
    let mut tags = concord::stream::channel_binding_tags(&h.channel.id_hex, 0);
    tags.extend([s(&["wepoch", "1"]), vec!["wcert".into(), cert]]);
    let rumor = Rumor::new(kinds::MESSAGE, "news", tags, &alice.public_key().to_hex(), Some(now_ms()), None);
    let read_key: StreamKey = (&h.channel.current().key).into();
    let at_writer = StreamKey { pk: writer.public_key(), conv_key: read_key.conv_key, sk: Some(writer.secret_key().clone()), restricted: false };
    let wrap = concord::stream::seal_and_wrap(&rumor, concord::kinds::Plane::Chat, &at_writer, &alice, Default::default()).unwrap();
    let view = h.client.channel(&h.channel.id_hex).unwrap();
    assert!(crate::client::channel_addresses(&view).contains(&writer.public_key()), "the writer address is subscribed");
    let opened = crate::client::open_chat(&wrap, &view).expect("opens at the writer address");
    assert_eq!(opened.writer_epoch, Some(1));
    assert_eq!(h.router.on_concord_chat(&opened, &h.link).await.unwrap().len(), 1);

    // The same rumor replayed at the read address is refused outright.
    let replayed = concord::stream::seal_and_wrap(&rumor, concord::kinds::Plane::Chat, &read_key, &alice, Default::default()).unwrap();
    assert!(crate::client::open_chat(&replayed, &view).is_none());

    // The owner manages the channel: their post stands at the read address too.
    let mut owner_tags = concord::stream::channel_binding_tags(&h.channel.id_hex, 0);
    owner_tags.push(s(&["x", "y"]));
    let owner = h.client.folded().unwrap().owner.clone();
    let rumor = Rumor::new(kinds::MESSAGE, "from the owner", owner_tags, &owner, Some(now_ms()), None);
    let from_owner = OpenedChat { ms: rumor.created_at * 1000, rumor, channel_id_hex: h.channel.id_hex.clone(), epoch: 0, writer_epoch: None };
    assert_eq!(h.router.on_concord_chat(&from_owner, &h.link).await.unwrap().len(), 1);
}

#[test]
fn what_is_held_keeps_to_its_caps_letting_the_furthest_from_now_go_first() {
    let now = now_ms();
    let chat = |author: &Keys, ms: u64| {
        let rumor = Rumor::new(kinds::MESSAGE, "x", vec![], &author.public_key().to_hex(), Some(ms), None);
        OpenedChat { ms, rumor, channel_id_hex: "c".into(), epoch: 0, writer_epoch: None }
    };
    let (alice, bob) = (Keys::generate(), Keys::generate());
    let mut held = super::Held::default();
    for i in 0..60u64 {
        held.keep(&chat(&alice, now - i * 1_000));
    }
    held.keep(&chat(&bob, now));
    let by = |k: &Keys| held.chats.iter().filter(|c| c.author() == k.public_key().to_hex()).count();
    assert_eq!((by(&alice), by(&bob)), (super::HELD_PER_AUTHOR, 1));
    assert!(held.chats.iter().all(|c| now - c.ms < 50_000), "the furthest from now went first");
}

#[tokio::test]
async fn a_held_post_is_mirrored_once_the_fold_stands_behind_it() {
    let h = harness();
    h.restrict();
    let bob = Keys::generate();
    let held = h.chat(&bob, kinds::MESSAGE, "held for now", vec![]);
    assert!(h.router.on_concord_chat(&held, &h.link).await.unwrap().is_empty());
    h.router.rejudge_held(&h.link).await;
    assert!(h.sent().is_empty(), "nothing moved, so it is still held");

    // Bob is made a channel manager, whose posts stand (CORD-03 §1).
    let mut f = (*h.client.folded().unwrap()).clone();
    let role = hex::encode([5u8; 32]);
    f.roster.roles.push(Role::new(&role, "Managers", 2, perm::MANAGE_CHANNELS, RoleScope::Server));
    f.roster.grants.push(MemberGrant { member: bob.public_key().to_hex(), role_ids: vec![role], control_wrap: None });
    h.client.set_folded(f);
    h.router.rejudge_held(&h.link).await;
    assert_eq!(h.sent().iter().map(|m| m.content.as_str()).collect::<Vec<_>>(), ["held for now"], "a late arrival");
    h.router.rejudge_held(&h.link).await;
    assert_eq!(h.sent().len(), 1, "and only once");
}

#[tokio::test]
async fn a_private_armada_channel_on_ranked_roles_takes_nothing_from_puppets() {
    let h = harness();
    h.rank();
    let mut f = (*h.client.folded().unwrap()).clone();
    f.channels.get_mut(&h.channel.id_hex).unwrap().private = true;
    h.client.set_folded(f);
    // No overwrite lets a puppet in, so Armada would collapse its posts. (The
    // harness holds no private key, so this asks the client directly.)
    let puppet = h.puppets.get(USER).unwrap();
    let refused = h.client.post_refusal(&h.channel, &puppet.keys, kinds::MESSAGE).expect("refused");
    assert!(refused.to_string().contains("private"), "{refused}");
    // Nor its reactions: one by a member without Add Reactions there isn't counted (CORD-04 §8).
    assert!(h.client.post_refusal(&h.channel, &puppet.keys, kinds::REACTION).is_some());
}

#[tokio::test]
async fn a_member_denied_send_messages_is_collapsed_and_not_mirrored() {
    let h = harness();
    h.rank();
    let alice = Keys::generate();
    let mut f = (*h.client.folded().unwrap()).clone();
    f.roster.overwrites.push(Overwrite { scope: h.channel.id_hex.clone(), target: OverwriteTarget::Member(alice.public_key().to_hex()), allow: 0, deny: perm::SEND_MESSAGES });
    h.client.set_folded(f);
    let muted = h.chat(&alice, kinds::MESSAGE, "hi", vec![]);
    assert!(h.router.on_concord_chat(&muted, &h.link).await.unwrap().is_empty());
    let other = h.chat(&Keys::generate(), kinds::MESSAGE, "hi", vec![]);
    assert_eq!(h.router.on_concord_chat(&other, &h.link).await.unwrap().len(), 1);
}

// ── Approval to post ────────────────────────────────────────────────────────

/// What turning on "Require approval to post" leaves (Armada `approvalGate.ts`):
/// `@everyone` can't post, react or join calls, a plain Role can, and the
/// Channel is Locked at writer epoch 1.
struct Gate {
    secret: [u8; 32],
    certifier: Keys,
    role: String,
    address: PublicKey,
}

use concord::derive::channel_writer_group_key;
use nostr::prelude::PublicKey;

impl Harness {
    fn gate(&self) -> Gate {
        use concord::writers::{Spell, empty_ledger, ledger_appended_locked};
        self.rank();
        let mut f = (*self.client.folded().unwrap()).clone();
        let takes = perm::SEND_MESSAGES | perm::SEND_IN_THREADS | perm::ATTACH_FILES | perm::ADD_REACTIONS | perm::CONNECT;
        f.roster.everyone = Some(perm::EVERYONE_DEFAULT & !takes);
        let role = hex::encode([5u8; 32]);
        let mut verified = Role::new(&role, "Verified", 2, takes, RoleScope::Server);
        verified.rank = Some("a".into());
        f.roster.roles.push(verified);
        let chan = self.channel.id_hex.clone();
        let (secret, certifier) = ([42u8; 32], Keys::generate());
        let address = channel_writer_group_key(&secret, &concord::hex32(&chan).unwrap(), 1).pubkey();
        let spell = Spell::Writer { epoch: 1, pk: address.to_hex(), root: 0, by: f.owner.clone(), certifier: Some(certifier.public_key().to_hex()) };
        f.writers.insert(chan.clone(), ledger_appended_locked(&empty_ledger(&chan), now_ms() - 60_000, spell).unwrap());
        self.client.set_folded(f);
        Gate { secret, certifier, role, address }
    }

    /// An Armada moderator approves `member`: a Grant of the approval Role.
    fn approve(&self, gate: &Gate, member: &Keys) {
        let mut f = (*self.client.folded().unwrap()).clone();
        f.roster.grants.push(MemberGrant { member: member.public_key().to_hex(), role_ids: vec![gate.role.clone()], control_wrap: None });
        self.client.set_folded(f);
    }

    /// A moderator's writer duty hands `to` the epoch's secret and their
    /// certificate on the Channel's access plane.
    fn deliver_writer(&self, gate: &Gate, to: &Keys) {
        use concord::delivery::{WriterDelivery, build_writer_deliveries};
        let chan = concord::hex32(&self.channel.id_hex).unwrap();
        let me = to.public_key().to_hex();
        let cert = concord::writers::sign_writer_cert(gate.certifier.secret_key(), &concord::writers::cert_digest(&self.client.community().id(), &chan, 1, &to.public_key().to_bytes()));
        let wd = WriterDelivery { writer: Some(gate.address.to_hex()), certs: vec![(me.clone(), cert)], ..Default::default() };
        let deliverer = Keys::generate();
        let plane: StreamKey = (&self.client.community().access_plane(&chan)).into();
        let scope = concord::derive::writer_scope(&chan);
        for rumor in build_writer_deliveries(&deliverer, &scope, 1, &gate.secret, &[me], now_ms() / 1000, &wd).unwrap() {
            self.relay.inject(concord::stream::seal_and_wrap(&rumor, concord::kinds::Plane::Rekey, &plane, &deliverer, Default::default()).unwrap());
        }
    }

    /// Every write published at the gate's writer address, opened as Armada reads it.
    fn writes_at(&self, gate: &Gate) -> Vec<OpenedChat> {
        let view = self.client.channel(&self.channel.id_hex).unwrap();
        self.relay.published().iter().filter(|e| e.pubkey == gate.address).map(|e| crate::client::open_chat(e, &view).expect("opens at the writer address")).collect()
    }
}

#[tokio::test]
async fn a_discord_member_posts_once_an_armada_moderator_approves_them() {
    let h = harness();
    let gate = h.gate();
    h.read_guestbook().await;
    let puppet = h.puppets.get(USER).unwrap();

    // Not approved yet: nothing is posted, but the puppet joins under its
    // Discord name, so Armada lists it among the members awaiting approval.
    assert_eq!(h.router.on_discord_message(discord_msg(), &h.link).await.unwrap(), None);
    assert_eq!(h.router.on_discord_message(DiscordInboundMessage { id: "2".into(), ..discord_msg() }, &h.link).await.unwrap(), None);
    assert!(h.chats().is_empty() && h.writes_at(&gate).is_empty());
    assert_eq!(h.guestbook_of_kind(kinds::JOIN_LEAVE).len(), 1, "joined once");
    let named: Vec<String> = h.guestbook_of_kind(kinds::NICKNAME).into_iter().map(|r| r.content).collect();
    assert_eq!(named, ["mk"], "named as on Discord");
    let sent = h.sent();
    assert_eq!(sent.len(), 1, "the Discord channel is told once");
    assert!(sent[0].content.contains("Awaiting approval"), "{}", sent[0].content);

    // Approved, and handed the writer key the way Armada's members are: the
    // next message goes out at the writer address, certified, and stands.
    h.approve(&gate, &puppet.keys);
    h.deliver_writer(&gate, &puppet.keys);
    let id = h.router.on_discord_message(DiscordInboundMessage { id: "3".into(), ..discord_msg() }, &h.link).await.unwrap().expect("bridged");
    let posts = h.writes_at(&gate);
    assert_eq!(posts.len(), 1);
    assert_eq!((posts[0].rumor_id(), posts[0].author(), posts[0].writer_epoch), (id.as_str(), puppet.pk.as_str(), Some(1)));
    assert_eq!(h.client.judge(&posts[0]), Verdict::Stands);

    // The Channel is Locked, so its reaction rides the writer address too.
    let on_it = DiscordReaction { message_id: "3".into(), ..reaction(USER, "🔥", None) };
    h.router.on_discord_reaction(&on_it, &h.link).await.unwrap().expect("reacted");
    let react = h.writes_at(&gate).pop().unwrap();
    assert_eq!((react.kind(), react.writer_epoch), (kinds::REACTION, Some(1)));
    assert_eq!(h.client.judge(&react), Verdict::Stands);

    // Someone not approved reacts: not posted, not even at the read address.
    let theirs = DiscordReaction { message_id: "3".into(), ..reaction("43", "🔥", None) };
    assert_eq!(h.router.on_discord_reaction(&theirs, &h.link).await.unwrap(), None);
    assert_eq!(h.writes_at(&gate).len(), 2);
    assert!(h.chats().is_empty(), "nothing at the read address, which a Locked window ignores");
}

/// Records who it was asked to admit, and says they hold the Role.
#[derive(Default)]
struct FakeAdmit {
    asked: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl crate::auto_role::Admit for FakeAdmit {
    async fn admit(&self, _link: &ChannelLink, puppet_pk: &str) -> Option<String> {
        self.asked.lock().unwrap().push(puppet_pk.to_owned());
        Some("Discord".into())
    }
}

#[tokio::test]
async fn a_refused_member_is_admitted_with_the_bridged_role_only_for_a_recent_post() {
    let admit = Arc::new(FakeAdmit::default());
    let h = harness_with(|o, _| o.admit = Some(admit.clone() as Arc<dyn crate::auto_role::Admit>));
    h.gate();
    let puppet = h.puppets.get(USER).unwrap();

    // A history copy or catch-up replays old posts, refused just the same:
    // no Grant for every member who ever posted.
    let old = DiscordInboundMessage { timestamp_ms: Some(now_ms() - 3_600_000), ..discord_msg() };
    assert_eq!(h.router.on_discord_message(old, &h.link).await.unwrap(), None);
    assert!(admit.asked.lock().unwrap().is_empty());

    let live = DiscordInboundMessage { id: "2".into(), timestamp_ms: Some(now_ms()), ..discord_msg() };
    assert_eq!(h.router.on_discord_message(live, &h.link).await.unwrap(), None, "still waiting on a writer key");
    assert_eq!(*admit.asked.lock().unwrap(), vec![puppet.pk.clone()]);
    let told: Vec<String> = h.sent().into_iter().map(|m| m.content).collect();
    assert!(told.iter().any(|c| c.contains("given the Discord role")), "{told:?}");
}

#[tokio::test]
async fn a_locked_channel_mirrors_only_the_reactions_its_ledger_stands_behind() {
    let h = harness();
    let gate = h.gate();
    let owner = h.client.folded().unwrap().owner.clone();
    let rumor = Rumor::new(kinds::MESSAGE, "rules", concord::stream::channel_binding_tags(&h.channel.id_hex, 0), &owner, Some(now_ms()), None);
    let original = OpenedChat { ms: rumor.created_at * 1000, rumor, channel_id_hex: h.channel.id_hex.clone(), epoch: 0, writer_epoch: None };
    let ids = h.router.on_concord_chat(&original, &h.link).await.unwrap();
    assert_eq!(ids.len(), 1, "the owner's post stands at the read address");

    // A reaction left at the read address is held by every Armada reader.
    let stray = h.chat(&Keys::generate(), kinds::REACTION, "👍", vec![s(&["e", original.rumor_id()])]);
    h.router.on_concord_chat(&stray, &h.link).await.unwrap();
    assert!(h.webhooks.reactions.lock().unwrap().is_empty());

    // An approved member's, at the writer address with their certificate, stands.
    let alice = Keys::generate();
    h.approve(&gate, &alice);
    let cert = concord::writers::sign_writer_cert(
        gate.certifier.secret_key(),
        &concord::writers::cert_digest(&h.client.community().id(), &concord::hex32(&h.channel.id_hex).unwrap(), 1, &alice.public_key().to_bytes()),
    );
    let certified = h.chat(&alice, kinds::REACTION, "👍", vec![s(&["e", original.rumor_id()]), s(&["wepoch", "1"]), vec!["wcert".into(), cert]]);
    h.router.on_concord_chat(&certified, &h.link).await.unwrap();
    assert_eq!(*h.webhooks.reactions.lock().unwrap(), vec![(ids[0].clone(), "👍".into())]);
}

#[tokio::test]
async fn mirrors_custom_discord_emoji_as_native_markup() {
    let h = harness();
    let tags = vec![s(&["emoji", "blob", "https://cdn.discordapp.com/emojis/123.png"])];
    let chat = h.chat(&Keys::generate(), kinds::MESSAGE, "hi :blob:", tags);
    h.router.on_concord_chat(&chat, &h.link).await.unwrap();
    assert_eq!(h.sent()[0].content, "hi <:blob:123>");
}

/// A community emoji's tags (CORD-04 §11), as Armada sends them.
fn sealed_emoji(name: &str) -> [Vec<String>; 2] {
    let url = format!("https://blossom.example/{name}");
    let hex = |c: &str, n: usize| c.repeat(n);
    [
        s(&["emoji", name, &url]),
        vec![
            "imeta".into(),
            format!("url {url}"),
            "m image/png".into(),
            "encryption-algorithm aes-gcm".into(),
            format!("decryption-key {}", hex("a", 64)),
            format!("decryption-nonce {}", hex("b", 32)),
            format!("ox {}", hex("c", 64)),
        ],
    ]
}

#[tokio::test]
async fn a_community_emoji_is_the_servers_of_that_name_or_text_and_never_a_file() {
    let h = with_blobs();
    h.webhooks.emoji.lock().unwrap().insert("party".into(), ("77".into(), true));
    let tags: Vec<Vec<String>> = [sealed_emoji("party"), sealed_emoji("cat-1")].concat();
    let chat = h.chat(&Keys::generate(), kinds::MESSAGE, ":party: `:party:` :cat-1:", tags.clone());
    let ids = h.router.on_concord_chat(&chat, &h.link).await.unwrap();
    let sent = h.sent().pop().unwrap();
    assert_eq!((sent.content.as_str(), sent.files.len()), ("<a:party:77> `:party:` :cat-1:", 0));
    assert_eq!(h.blobs.downloads.load(Ordering::SeqCst), 0, "nor fetched as one");

    // Reactions the same: the server's own, or nothing.
    let react = |emoji: &str| h.chat(&Keys::generate(), kinds::REACTION, emoji, [vec![s(&["e", chat.rumor_id()])], tags.clone()].concat());
    h.router.on_concord_chat(&react(":cat-1:"), &h.link).await.unwrap();
    h.router.on_concord_chat(&react(":party:"), &h.link).await.unwrap();
    assert_eq!(*h.webhooks.reactions.lock().unwrap(), [(ids[0].clone(), "party:77".into())]);
}

#[tokio::test]
async fn a_shared_time_crosses_both_ways_as_one() {
    let h = harness();
    let time = s(&["time", "3", "23", "1618953600", "R"]);
    h.router.on_concord_chat(&h.chat(&Keys::generate(), kinds::MESSAGE, "at 2021-04-20 21:20 UTC!", vec![time.clone()]), &h.link).await.unwrap();
    assert_eq!(h.sent()[0].content, "at <t:1618953600:R>!");

    let msg = DiscordInboundMessage { content: "at <t:1618953600:R>! `<t:1618953600>`".into(), ..discord_msg() };
    h.router.on_discord_message(msg, &h.link).await.unwrap();
    let rumor = h.chats().pop().unwrap().rumor;
    assert_eq!(rumor.content, "at 2021-04-20 21:20 UTC! `<t:1618953600>`");
    assert_eq!(rumor.tags.iter().filter(|t| t[0] == "time").collect::<Vec<_>>(), [&time]);
}

// ── Replies ─────────────────────────────────────────────────────────────────

#[tokio::test]
async fn discord_reply_to_a_mirrored_armada_message_carries_a_q_tag() {
    let h = harness();
    let alice = Keys::generate();
    let original = h.chat(&alice, kinds::MESSAGE, "question?", vec![]);
    let mirrored = h.router.on_concord_chat(&original, &h.link).await.unwrap();
    let reply = DiscordInboundMessage { id: "5".into(), referenced_message_id: Some(mirrored[0].clone()), ..discord_msg() };
    h.router.on_discord_message(reply, &h.link).await.unwrap();
    let opened = h.chats().pop().unwrap();
    assert!(opened.rumor.tags.contains(&vec!["q".into(), original.rumor_id().into(), String::new(), alice.public_key().to_hex()]));

    // A reply to a bridged Discord message names the puppet as author.
    let again = DiscordInboundMessage { id: "6".into(), referenced_message_id: Some("5".into()), ..discord_msg() };
    h.router.on_discord_message(again, &h.link).await.unwrap();
    let q = h.chats().pop().unwrap().rumor.tags.into_iter().find(|t| t[0] == "q").unwrap();
    assert_eq!(q[3], h.puppets.get(USER).unwrap().pk);
}

#[tokio::test]
async fn concord_reply_names_what_it_answers_above_its_text() {
    let h = harness();
    let alice = Keys::generate();
    let original = h.chat(&alice, kinds::MESSAGE, "first", vec![]);
    h.router.on_concord_chat(&original, &h.link).await.unwrap();
    let reply = h.chat(&Keys::generate(), kinds::MESSAGE, "second", vec![s(&["q", original.rumor_id(), "", ""])]);
    h.router.on_concord_chat(&reply, &h.link).await.unwrap();
    // Above the text, as Discord draws a reply, not in an embed below it.
    let sent = &h.sent()[1];
    let name = fallback_profile(&alice.public_key().to_hex()).name;
    assert_eq!(sent.content, format!("{REPLY_LINE}**{name}** · [jump](https://discord.com/channels/g1/c1/9000)\nsecond"));
}

#[tokio::test]
async fn a_reply_to_a_discord_member_names_them_by_their_own_mention() {
    let h = harness();
    let rumor_id = h.router.on_discord_message(discord_msg(), &h.link).await.unwrap().unwrap();
    let puppet = h.puppets.get(USER).unwrap().pk;
    let reply = h.chat(&Keys::generate(), kinds::MESSAGE, "hi back", vec![s(&["q", &rumor_id, "", &puppet]), s(&["p", &puppet])]);
    h.router.on_concord_chat(&reply, &h.link).await.unwrap();
    assert_eq!(h.sent()[0].content, format!("{REPLY_LINE}<@{USER}> · [jump](https://discord.com/channels/g1/c1/111222333)\nhi back"));
}

#[tokio::test]
async fn a_reply_with_no_text_is_its_line() {
    let h = harness();
    let rumor_id = h.router.on_discord_message(discord_msg(), &h.link).await.unwrap().unwrap();
    let reply = h.chat(&Keys::generate(), kinds::MESSAGE, "", vec![s(&["q", &rumor_id, "", ""])]);
    h.router.on_concord_chat(&reply, &h.link).await.unwrap();
    assert_eq!(h.sent()[0].content, format!("{REPLY_LINE}<@{USER}> · [jump](https://discord.com/channels/g1/c1/111222333)"));
}

#[tokio::test]
async fn mentions_name_a_bridged_discord_member_and_an_armada_member() {
    use crate::relays::RelayLike;
    use nostr::prelude::*;
    let h = harness();
    // The router meets the Discord member's puppet when they post.
    h.router.on_discord_message(discord_msg(), &h.link).await.unwrap();
    let puppet = h.puppets.get(USER).unwrap().keys.public_key();
    // An Armada member named by their profile, which can't restyle or link anything.
    let bob = Keys::generate();
    h.relay.publish(&EventBuilder::new(Kind::Metadata, r#"{"name":"Bob [x](y) <@1>"}"#).finalize(&bob).unwrap()).await.unwrap();
    let stranger = Keys::generate().public_key().to_bech32().unwrap();
    let text = format!("hey nostr:{} and nostr:{} and nostr:{stranger}", puppet.to_bech32().unwrap(), bob.public_key().to_bech32().unwrap());
    h.router.on_concord_chat(&h.chat(&Keys::generate(), kinds::MESSAGE, &text, vec![]), &h.link).await.unwrap();
    let content = &h.sent()[0].content;
    assert_eq!(content, &format!("hey <@{USER}> and @Bob \\[x\\]\\(y\\) \\<@1\\> and @{}…", &stranger[..13]));
}

#[tokio::test]
async fn an_edited_reply_keeps_the_line_naming_what_it_answers() {
    let h = harness_with(|o, _| o.bridge_edits = true);
    let original = h.chat(&Keys::generate(), kinds::MESSAGE, "first", vec![]);
    h.router.on_concord_chat(&original, &h.link).await.unwrap();
    let bob = Keys::generate();
    let reply = h.chat(&bob, kinds::MESSAGE, "second", vec![s(&["q", original.rumor_id(), "", ""])]);
    h.router.on_concord_chat(&reply, &h.link).await.unwrap();
    h.router.on_concord_chat(&h.chat(&bob, kinds::EDIT, "second, edited", vec![s(&["e", reply.rumor_id()])]), &h.link).await.unwrap();
    let (id, content) = h.webhooks.edited.lock().unwrap().last().cloned().unwrap();
    let line = h.sent()[1].content.lines().next().unwrap().to_owned();
    assert_eq!((id.as_str(), content), ("9001", format!("{line}\nsecond, edited")));
    // And again, from the edited text.
    h.router.on_concord_chat(&h.chat(&bob, kinds::EDIT, "third", vec![s(&["e", reply.rumor_id()])]), &h.link).await.unwrap();
    assert_eq!(h.webhooks.edited.lock().unwrap().last().unwrap().1, format!("{line}\nthird"));
}

// ── Deletes ─────────────────────────────────────────────────────────────────

#[tokio::test]
async fn discord_delete_of_a_bridged_message_publishes_a_puppet_kind_5() {
    let h = harness();
    let rumor_id = h.router.on_discord_message(discord_msg(), &h.link).await.unwrap().unwrap();
    let del = DiscordMessageDelete { id: "111222333".into(), channel_id: "c1".into(), guild_id: "g1".into() };
    h.router.on_discord_delete(&del, &h.link).await.unwrap().expect("tombstoned");
    let tomb = h.chats().pop().unwrap();
    assert_eq!(tomb.rumor.kind, kinds::DELETE);
    assert_eq!(tomb.rumor.tag_value("e"), Some(rumor_id.as_str()));
    assert!(has_proxy_tag(&tomb.rumor.tags));

    // A mirror of an Armada member's message stops at Discord.
    let theirs = h.chat(&Keys::generate(), kinds::MESSAGE, "x", vec![]);
    let ids = h.router.on_concord_chat(&theirs, &h.link).await.unwrap();
    let del = DiscordMessageDelete { id: ids[0].clone(), channel_id: "c1".into(), guild_id: "g1".into() };
    assert_eq!(h.router.on_discord_delete(&del, &h.link).await.unwrap(), None);
}

#[tokio::test]
async fn concord_delete_honors_the_author_and_moderators_only() {
    let h = harness();
    let (alice, stranger, moderator) = (Keys::generate(), Keys::generate(), Keys::generate());
    let original = h.chat(&alice, kinds::MESSAGE, &"word ".repeat(600), vec![]);
    let ids = h.router.on_concord_chat(&original, &h.link).await.unwrap();
    let delete = |who: &Keys| h.chat(who, kinds::DELETE, "", vec![s(&["e", original.rumor_id()])]);

    h.router.on_concord_chat(&delete(&stranger), &h.link).await.unwrap();
    assert!(h.webhooks.deleted.lock().unwrap().is_empty());
    h.router.on_concord_chat(&delete(&alice), &h.link).await.unwrap();
    assert_eq!(*h.webhooks.deleted.lock().unwrap(), ids);

    // A moderator hide stands only with a citation of their Grant (CORD-03 §3):
    // uncited, it waits for a Grant this fold may not have read.
    h.webhooks.deleted.lock().unwrap().clear();
    let vac = h.promote(&moderator);
    h.router.on_concord_chat(&delete(&moderator), &h.link).await.unwrap();
    assert!(h.webhooks.deleted.lock().unwrap().is_empty());
    let cited = h.chat(&moderator, kinds::DELETE, "", vec![s(&["e", original.rumor_id()]), vac]);
    h.router.on_concord_chat(&cited, &h.link).await.unwrap();
    assert_eq!(*h.webhooks.deleted.lock().unwrap(), ids);
}

#[tokio::test]
async fn a_moderator_cannot_hide_a_higher_ranked_members_message() {
    let h = harness();
    let (admin, moderator) = (Keys::generate(), Keys::generate());
    // The admin holds a Role above the moderator's.
    let mut f = (*h.client.folded().unwrap()).clone();
    let admin_role = hex::encode([8u8; 32]);
    f.roster.roles.push(Role::new(&admin_role, "Admin", 1, perm::MANAGE_ROLES, RoleScope::Server));
    f.roster.grants.push(MemberGrant { member: admin.public_key().to_hex(), role_ids: vec![admin_role], control_wrap: None });
    h.client.set_folded(f);
    let vac = h.promote(&moderator);
    let original = h.chat(&admin, kinds::MESSAGE, "from the top", vec![]);
    h.router.on_concord_chat(&original, &h.link).await.unwrap();
    let hide = h.chat(&moderator, kinds::DELETE, "", vec![s(&["e", original.rumor_id()]), vac]);
    h.router.on_concord_chat(&hide, &h.link).await.unwrap();
    assert!(h.webhooks.deleted.lock().unwrap().is_empty());
}

#[tokio::test]
async fn what_is_deleted_before_it_comes_is_not_mirrored() {
    let h = harness();
    let (alice, moderator) = (Keys::generate(), Keys::generate());
    let vac = h.promote(&moderator);
    let posts: Vec<_> = (0..3).map(|i| h.chat(&alice, kinds::MESSAGE, &format!("{i}"), vec![])).collect();
    let delete = |who: &Keys, what: &OpenedChat, more: Option<Vec<String>>| {
        h.chat(who, kinds::DELETE, "", [s(&["e", what.rumor_id()])].into_iter().chain(more).collect())
    };
    let deletions = [delete(&alice, &posts[0], None), delete(&moderator, &posts[1], Some(vac)), delete(&Keys::generate(), &posts[2], None)];
    for chat in deletions.iter().chain(&posts) {
        h.router.on_concord_chat(chat, &h.link).await.unwrap();
    }
    assert_eq!(h.sent().iter().map(|m| m.content.as_str()).collect::<Vec<_>>(), ["2"], "not for a stranger's word");

    let like = h.chat(&alice, kinds::REACTION, "+", vec![s(&["e", posts[2].rumor_id()])]);
    for chat in [delete(&alice, &like, None), like] {
        h.router.on_concord_chat(&chat, &h.link).await.unwrap();
    }
    assert!(h.webhooks.reactions.lock().unwrap().is_empty());

    for i in 0..EARLY_MAX {
        let gone = h.chat(&alice, kinds::MESSAGE, &format!("gone {i}"), vec![]);
        h.router.on_concord_chat(&delete(&alice, &gone, None), &h.link).await.unwrap();
    }
    assert_eq!(h.router.early.lock().unwrap().len(), EARLY_MAX);

    // What names no rumor would only take its room.
    let of_nothing = h.chat(&alice, kinds::DELETE, "", vec![s(&["e", &"a".repeat(28_000)])]);
    h.router.on_concord_chat(&of_nothing, &h.link).await.unwrap();
    assert!(h.router.early.lock().unwrap().iter().all(|early| early.target.len() == 64));
}

/// Mirrored first, each would be public again until its deletion's turn came.
#[tokio::test]
async fn a_stretch_of_history_leaves_out_what_it_goes_on_to_delete() {
    let h = harness();
    let (alice, moderator, banned) = (Keys::generate(), Keys::generate(), Keys::generate());
    let vac = h.promote(&moderator);
    h.ban(&banned.public_key().to_hex());
    let posts: Vec<_> = (0..6).map(|i| h.chat(&alice, kinds::MESSAGE, &format!("{i}"), vec![])).collect();
    let delete = |who: &Keys, what: &[usize], more: Option<&Vec<String>>| {
        let named = what.iter().map(|i| s(&["e", posts[*i].rumor_id()]));
        h.chat(who, kinds::DELETE, "", named.chain(more.cloned()).collect())
    };
    let mut ahead = delete(&alice, &[4], None);
    ahead.ms += 2 * concord::judge::FUTURE_HOLD_MS + 3_600_000;
    let deletions =
        [delete(&alice, &[0, 1], None), delete(&moderator, &[2], Some(&vac)), delete(&Keys::generate(), &[3], None), delete(&banned, &[3], Some(&vac)), ahead];
    let history: Vec<_> = posts.iter().chain(&deletions).cloned().collect();
    let left: Vec<_> = h.router.without_deleted(history, &h.link).into_iter().map(|c| (c.kind(), c.content().to_owned())).collect();
    let said: Vec<_> = left.iter().filter(|(kind, _)| *kind == kinds::MESSAGE).map(|(_, said)| said.as_str()).collect();
    assert_eq!(said, ["3", "4", "5"]);
    // Each may name something mirrored before.
    assert_eq!(left.iter().filter(|(kind, _)| *kind == kinds::DELETE).count(), deletions.len());
}

#[tokio::test]
async fn only_so_many_posts_dated_ahead_wait_and_none_goes_out_once_the_bridge_stops() {
    let h = harness();
    let alice = Keys::generate();
    let ahead = |by: u64| {
        let mut chat = h.chat(&alice, kinds::MESSAGE, &format!("by {by}"), vec![]);
        chat.ms = now_ms() + super::FUTURE_HOLD_MS + by;
        chat
    };
    let chats: Vec<_> = (0..super::MAX_AHEAD + 5).map(|i| ahead(500 + i as u64)).collect();
    let post = |chat| h.router.on_concord_chat(chat, &h.link);
    futures_util::future::try_join_all(chats.iter().map(post)).await.unwrap();
    assert_eq!(h.sent().len(), super::MAX_AHEAD);
    assert_eq!((h.router.ahead.load(Ordering::SeqCst), h.router.queued.load(Ordering::SeqCst)), (0, 0));

    let waiting = ahead(60_000);
    let (waited, _) = tokio::join!(tokio::time::timeout(Duration::from_secs(20), post(&waiting)), async { h.router.stop() });
    assert!(waited.expect("nor does it go on waiting").unwrap().is_empty());
    let mirrored = h.rows()[0].concord_rumor_id.clone();
    for late in [h.chat(&alice, kinds::MESSAGE, "late", vec![]), h.chat(&alice, kinds::REACTION, "+", vec![s(&["e", &mirrored])])] {
        assert!(h.router.on_concord_chat(&late, &h.link).await.unwrap().is_empty());
    }
    assert_eq!(h.sent().len(), super::MAX_AHEAD);
    assert!(h.webhooks.reactions.lock().unwrap().is_empty());
}

/// A Blossom that holds each download until it is told to go on.
struct SlowBlobs(tokio::sync::Semaphore);

#[async_trait]
impl BlobPort for SlowBlobs {
    async fn download(&self, _: &str, _: usize) -> anyhow::Result<(Vec<u8>, String)> {
        self.0.acquire().await?.forget();
        Ok((b"meow".to_vec(), "image/png".into()))
    }
    async fn upload(&self, data: &[u8], _: &str, _: &Keys) -> anyhow::Result<Uploaded> {
        Ok(Uploaded { url: "https://blossom.example/1".into(), sha256: hex::encode(Sha256::digest(data)) })
    }
}

#[tokio::test]
async fn a_discord_message_deleted_while_its_files_are_copied_stays_there() {
    let blobs = Arc::new(SlowBlobs(tokio::sync::Semaphore::new(0)));
    let h = harness_with(|o, _| o.blobs = Some(blobs.clone()));
    let msg = DiscordInboundMessage { attachments: vec![DiscordAttachmentIn::new("https://cdn.discordapp.com/1.png", "1.png", 0)], ..discord_msg() };
    let del = DiscordMessageDelete { id: msg.id.clone(), channel_id: "c1".into(), guild_id: "g1".into() };
    let delete = async {
        assert_eq!(h.router.on_discord_delete(&del, &h.link).await.unwrap(), None, "nothing to take back yet");
        blobs.0.add_permits(1);
    };
    let (posted, ()) = tokio::join!(h.router.on_discord_message(msg, &h.link), delete);
    assert_eq!(posted.unwrap(), None);
    assert!(h.chats().is_empty());
}

/// Its files can take minutes to copy, and one started again in its place mirrors it too.
#[tokio::test]
async fn a_message_on_its_way_stays_where_it_is_once_the_bridge_stops() {
    let blobs = Arc::new(SlowBlobs(tokio::sync::Semaphore::new(0)));
    let h = harness_with(|o, _| o.blobs = Some(blobs.clone()));
    let from_discord = DiscordInboundMessage { attachments: vec![DiscordAttachmentIn::new("https://cdn.discordapp.com/1.png", "1.png", 0)], ..discord_msg() };
    let picture = "https://blossom.example/2.png";
    let from_armada = h.chat(&Keys::generate(), kinds::MESSAGE, &format!("see {picture}"), vec![s(&["imeta", &format!("url {picture}"), "m image/png"])]);
    let stop = async {
        h.router.stop();
        blobs.0.add_permits(2);
    };
    let (to_armada, to_discord, ()) = tokio::join!(h.router.on_discord_message(from_discord, &h.link), h.router.on_concord_chat(&from_armada, &h.link), stop);
    assert_eq!((to_armada.unwrap(), to_discord.unwrap()), (None, vec![]));
    assert!(h.chats().is_empty() && h.sent().is_empty() && h.rows().is_empty());
}

/// A store that takes its time to note a message.
struct SlowStore(MemoryMappingStore, tokio::sync::Semaphore);

#[async_trait]
impl MappingStore for SlowStore {
    async fn insert(&self, row: &MessageMappingRow) -> anyhow::Result<()> {
        self.1.acquire().await?.forget();
        self.0.insert(row).await
    }
    async fn by_rumor_id(&self, id: &str) -> anyhow::Result<Vec<MessageMappingRow>> {
        self.0.by_rumor_id(id).await
    }
    async fn by_discord_id(&self, id: &str) -> anyhow::Result<Vec<MessageMappingRow>> {
        self.0.by_discord_id(id).await
    }
    async fn insert_reaction(&self, row: &ReactionMappingRow) -> anyhow::Result<()> {
        self.0.insert_reaction(row).await
    }
    async fn reaction_by_discord(&self, message: &str, user: &str, emoji: &str) -> anyhow::Result<Option<ReactionMappingRow>> {
        self.0.reaction_by_discord(message, user, emoji).await
    }
    async fn reaction_by_rumor_id(&self, id: &str) -> anyhow::Result<Option<ReactionMappingRow>> {
        self.0.reaction_by_rumor_id(id).await
    }
    async fn delete_reaction(&self, id: &str) -> anyhow::Result<()> {
        self.0.delete_reaction(id).await
    }
    async fn count_concord_reactions(&self, message: &str, emoji: &str) -> anyhow::Result<i64> {
        self.0.count_concord_reactions(message, emoji).await
    }
}

#[tokio::test]
async fn a_discord_message_deleted_before_its_post_is_noted_is_taken_back() {
    let h = harness();
    let store = Arc::new(SlowStore(MemoryMappingStore::default(), tokio::sync::Semaphore::new(0)));
    let router = BridgeRouter::new(
        h.client.clone(),
        PuppetCache::new(MASTER),
        store.clone(),
        h.webhooks.clone(),
        Arc::new(crate::profiles::Kind0ProfileResolver::new(Arc::new(h.relay.clone()))),
        SelfIds { application_id: "app1".into(), webhook_ids: Default::default() },
        RouterOptions::default(),
    );
    let msg = discord_msg();
    let del = DiscordMessageDelete { id: msg.id.clone(), channel_id: "c1".into(), guild_id: "g1".into() };
    let delete = async {
        while h.chats().is_empty() {
            tokio::task::yield_now().await;
        }
        assert_eq!(router.on_discord_delete(&del, &h.link).await.unwrap(), None, "it isn't noted yet");
        store.1.add_permits(1);
    };
    let (posted, ()) = tokio::join!(router.on_discord_message(msg, &h.link), delete);
    let chats = h.chats();
    let last = &chats.last().unwrap().rumor;
    assert_eq!((last.kind, last.tag_value("e")), (kinds::DELETE, Some(chats[0].rumor.id.as_str())));
    assert_eq!(posted.unwrap(), Some(chats[0].rumor.id.clone()));
}

// ── Reactions ───────────────────────────────────────────────────────────────

fn reaction(user: &str, name: &str, id: Option<&str>) -> DiscordReaction {
    DiscordReaction {
        message_id: "111222333".into(),
        channel_id: "c1".into(),
        guild_id: "g1".into(),
        emoji: DiscordEmoji { name: Some(name.into()), id: id.map(str::to_owned), animated: false },
        user: DiscordUserRef { id: user.into(), display: "r".into(), avatar_url: None, bot: false },
    }
}

use crate::types::DiscordEmoji;

#[tokio::test]
async fn discord_reactions_publish_and_tombstone_puppet_kind_7s() {
    let h = harness();
    let target = h.router.on_discord_message(discord_msg(), &h.link).await.unwrap().unwrap();
    let rid = h.router.on_discord_reaction(&reaction("42", "🔥", None), &h.link).await.unwrap().unwrap();
    let r = h.chats().pop().unwrap();
    assert_eq!((r.rumor.kind, r.rumor.content.as_str(), r.rumor.tag_value("e")), (kinds::REACTION, "🔥", Some(target.as_str())));

    // Custom emoji are NIP-30 shortcodes carrying the CDN image.
    h.router.on_discord_reaction(&reaction("42", "blob", Some("123")), &h.link).await.unwrap();
    let custom = h.chats().pop().unwrap();
    assert_eq!(custom.rumor.content, ":blob:");
    assert!(custom.rumor.tags.contains(&s(&["emoji", "blob", "https://cdn.discordapp.com/emojis/123.png"])));

    h.router.on_discord_reaction_remove(&reaction("42", "🔥", None), &h.link).await.unwrap().unwrap();
    let tomb = h.chats().pop().unwrap();
    assert_eq!((tomb.rumor.kind, tomb.rumor.tag_value("e"), tomb.rumor.tag_value("k")), (kinds::DELETE, Some(rid.as_str()), Some("7")));

    // Bots and unmapped messages are skipped.
    let bot = DiscordReaction { user: DiscordUserRef { bot: true, ..reaction("1", "🔥", None).user }, ..reaction("1", "🔥", None) };
    assert_eq!(h.router.on_discord_reaction(&bot, &h.link).await.unwrap(), None);
    let unmapped = DiscordReaction { message_id: "999".into(), ..reaction("1", "🔥", None) };
    assert_eq!(h.router.on_discord_reaction(&unmapped, &h.link).await.unwrap(), None);
}

#[tokio::test]
async fn concord_reactions_collapse_into_one_bot_reaction() {
    let h = harness();
    let original = h.chat(&Keys::generate(), kinds::MESSAGE, "x", vec![]);
    let ids = h.router.on_concord_chat(&original, &h.link).await.unwrap();
    let (a, b) = (Keys::generate(), Keys::generate());
    let like_a = h.chat(&a, kinds::REACTION, "+", vec![s(&["e", original.rumor_id()])]);
    let like_b = h.chat(&b, kinds::REACTION, "👍", vec![s(&["e", original.rumor_id()])]);
    h.router.on_concord_chat(&like_a, &h.link).await.unwrap();
    h.router.on_concord_chat(&like_b, &h.link).await.unwrap();
    assert_eq!(*h.webhooks.reactions.lock().unwrap(), vec![(ids[0].clone(), "👍".into()); 2]);
    // Shortcodes with no Discord image and plain text never reach Discord.
    h.router.on_concord_chat(&h.chat(&a, kinds::REACTION, ":blob:", vec![s(&["e", original.rumor_id()])]), &h.link).await.unwrap();
    h.router.on_concord_chat(&h.chat(&a, kinds::REACTION, "nice", vec![s(&["e", original.rumor_id()])]), &h.link).await.unwrap();
    assert_eq!(h.webhooks.reactions.lock().unwrap().len(), 2);

    h.router.on_concord_chat(&h.chat(&a, kinds::DELETE, "", vec![s(&["e", like_a.rumor_id()])]), &h.link).await.unwrap();
    assert!(h.webhooks.unreacted.lock().unwrap().is_empty(), "b still reacts");
    h.router.on_concord_chat(&h.chat(&b, kinds::DELETE, "", vec![s(&["e", like_b.rumor_id()])]), &h.link).await.unwrap();
    assert_eq!(*h.webhooks.unreacted.lock().unwrap(), vec![(ids[0].clone(), "👍".into())]);
}

// ── Edits ───────────────────────────────────────────────────────────────────

#[tokio::test]
async fn edits_do_nothing_by_default() {
    let h = harness();
    h.router.on_discord_message(discord_msg(), &h.link).await.unwrap();
    assert_eq!(h.router.on_discord_edit(&DiscordInboundMessage { content: "edited".into(), ..discord_msg() }, &h.link).await.unwrap(), None);
    let alice = Keys::generate();
    let original = h.chat(&alice, kinds::MESSAGE, "x", vec![]);
    h.router.on_concord_chat(&original, &h.link).await.unwrap();
    h.router.on_concord_chat(&h.chat(&alice, kinds::EDIT, "y", vec![s(&["e", original.rumor_id()])]), &h.link).await.unwrap();
    assert!(h.webhooks.edited.lock().unwrap().is_empty());
}

#[tokio::test]
async fn edits_cross_both_ways_when_enabled_author_only() {
    let h = harness_with(|o, _| o.bridge_edits = true);
    let target = h.router.on_discord_message(discord_msg(), &h.link).await.unwrap().unwrap();
    h.router.on_discord_edit(&DiscordInboundMessage { content: "edited".into(), ..discord_msg() }, &h.link).await.unwrap().unwrap();
    let edit = h.chats().pop().unwrap();
    assert_eq!((edit.rumor.kind, edit.rumor.content.as_str(), edit.rumor.tag_value("e")), (kinds::EDIT, "edited", Some(target.as_str())));

    let alice = Keys::generate();
    let original = h.chat(&alice, kinds::MESSAGE, "x", vec![]);
    let ids = h.router.on_concord_chat(&original, &h.link).await.unwrap();
    h.router.on_concord_chat(&h.chat(&Keys::generate(), kinds::EDIT, "hijack", vec![s(&["e", original.rumor_id()])]), &h.link).await.unwrap();
    assert!(h.webhooks.edited.lock().unwrap().is_empty());
    h.router.on_concord_chat(&h.chat(&alice, kinds::EDIT, "fixed", vec![s(&["e", original.rumor_id()])]), &h.link).await.unwrap();
    assert_eq!(*h.webhooks.edited.lock().unwrap(), vec![(ids[0].clone(), "fixed".into())]);
}

/// A file as a Discord message has it, there to be rehosted.
fn a_cat(h: &Harness) -> Vec<DiscordAttachmentIn> {
    let cdn = "https://cdn.discordapp.com/attachments/1/2/cat.png?ex=1";
    h.blobs.blobs.lock().unwrap().insert(cdn.into(), (b"png".to_vec(), "image/png".into()));
    vec![DiscordAttachmentIn::new(cdn, "cat.png", 0)]
}

#[tokio::test]
async fn a_discord_edit_brings_its_emoji_and_times_but_not_its_files_again() {
    let h = harness_with(|o, blobs| (o.bridge_edits, o.blobs) = (true, Some(blobs.clone() as Arc<dyn BlobPort>)));
    let msg = DiscordInboundMessage { attachments: a_cat(&h), ..discord_msg() };
    h.router.on_discord_message(msg.clone(), &h.link).await.unwrap();
    let edited = DiscordInboundMessage { content: "<:blob:123> at <t:1618953600:R>".into(), ..msg.clone() };
    h.router.on_discord_edit(&edited, &h.link).await.unwrap().expect("edited");
    let edit = h.chats().pop().unwrap().rumor;
    // The message's own `imeta` still shows the file below the text.
    assert_eq!(edit.content, ":blob: at 2021-04-20 21:20 UTC");
    assert!(edit.tags.contains(&s(&["emoji", "blob", "https://cdn.discordapp.com/emojis/123.png"])));
    assert!(edit.tags.contains(&s(&["time", "10", "30", "1618953600", "R"])), "{:?}", edit.tags);

    // Its text taken away leaves the file.
    h.router.on_discord_edit(&DiscordInboundMessage { content: String::new(), ..msg }, &h.link).await.unwrap().expect("edited");
    assert_eq!(h.chats().pop().unwrap().rumor.content, "");
    assert_eq!(h.router.on_discord_edit(&DiscordInboundMessage { content: String::new(), ..discord_msg() }, &h.link).await.unwrap(), None);

    // With nowhere to rehost it, the text is all that names the file.
    let h = harness_with(|o, _| o.bridge_edits = true);
    let msg = DiscordInboundMessage { attachments: a_cat(&h), ..discord_msg() };
    h.router.on_discord_message(msg.clone(), &h.link).await.unwrap();
    h.router.on_discord_edit(&DiscordInboundMessage { content: "edited".into(), ..msg.clone() }, &h.link).await.unwrap();
    assert_eq!(h.chats().pop().unwrap().rumor.content, format!("edited\n{}", msg.attachments[0].url));
}

#[tokio::test]
async fn a_discord_edit_still_links_the_file_that_wasnt_rehosted() {
    let h = harness_with(|o, blobs| (o.bridge_edits, o.blobs) = (true, Some(blobs.clone() as Arc<dyn BlobPort>)));
    let video = |signed: &str| DiscordAttachmentIn::new(&format!("https://cdn.discordapp.com/attachments/1/3/big.mp4?ex={signed}"), "big.mp4", 0);
    let msg = DiscordInboundMessage { attachments: [a_cat(&h), vec![video("1")]].concat(), ..discord_msg() };
    h.router.on_discord_message(msg.clone(), &h.link).await.unwrap();
    let sent = h.chats().pop().unwrap().rumor;
    assert!(sent.content.ends_with("/big.mp4?ex=1") && sent.tags.iter().filter(|t| t[0] == "imeta").count() == 1, "{sent:?}");
    // The edit's payload signs both links anew.
    let mut cat = a_cat(&h);
    cat[0].url = cat[0].url.replace("ex=1", "ex=2");
    let edited = |content: &str| DiscordInboundMessage { content: content.into(), attachments: [cat.clone(), vec![video("2")]].concat(), ..discord_msg() };
    for (text, want) in [("edited", format!("edited\n{}", video("2").url)), ("", video("2").url)] {
        h.router.on_discord_edit(&edited(text), &h.link).await.unwrap().expect("edited");
        assert_eq!(h.chats().pop().unwrap().rumor.content, want);
    }
}

#[tokio::test]
async fn an_armada_edit_grows_no_further_than_a_message_may() {
    let h = harness_with(|o, _| o.bridge_edits = true);
    h.webhooks.emoji.lock().unwrap().insert("ok".into(), ("1234567890123456789".into(), false));
    let alice = Keys::generate();
    let original = h.chat(&alice, kinds::MESSAGE, "x", sealed_emoji("ok").to_vec());
    h.router.on_concord_chat(&original, &h.link).await.unwrap();
    let long = h.chat(&alice, kinds::EDIT, &":ok:".repeat(1_000), vec![s(&["e", original.rumor_id()])]);
    h.router.on_concord_chat(&long, &h.link).await.unwrap();
    assert_eq!(h.sent().len(), MAX_DISCORD_PARTS);
    let last = h.sent().pop().unwrap().content;
    assert!(last.contains("<:ok:1234567890123456789>\n… ") && last.ends_with(" not mirrored"), "{last}");
}

#[tokio::test]
async fn an_armada_edit_keeps_the_messages_emoji_and_posts_no_link_to_its_files() {
    let h = harness_with(|o, blobs| (o.bridge_edits, o.blobs) = (true, Some(blobs.clone() as Arc<dyn BlobPort>)));
    h.webhooks.emoji.lock().unwrap().insert("party".into(), ("77".into(), false));
    let url = "https://blossom.example/abc";
    h.blobs.blobs.lock().unwrap().insert(url.into(), (b"png".to_vec(), "image/png".into()));
    let alice = Keys::generate();
    let tags = [vec![s(&["imeta", &format!("url {url}"), "m image/png"])], sealed_emoji("party").to_vec()].concat();
    let original = h.chat(&alice, kinds::MESSAGE, &format!(":party: look\n{url}"), tags);
    h.router.on_concord_chat(&original, &h.link).await.unwrap();
    assert_eq!((h.sent()[0].content.as_str(), h.sent()[0].files.len()), ("<:party:77> look", 1));

    // Armada's edit box holds the text as sent, the file's link included.
    let edit = |text: &str, tags: Vec<Vec<String>>| h.chat(&alice, kinds::EDIT, &format!("{text}\n{url}"), [vec![s(&["e", original.rumor_id()])], tags].concat());
    let shown = || h.webhooks.edited.lock().unwrap().last().unwrap().1.clone();
    let blob = s(&["emoji", "blob", "https://cdn.discordapp.com/emojis/1.png"]);
    let steps = [
        // From a client that tags none, then one naming another, then none again.
        (":party: at 2021-04-20 21:20 UTC", vec![s(&["time", "11", "31", "1618953600", "t"])], "<:party:77> at <t:1618953600:t>"),
        (":party: :blob:", vec![blob], "<:party:77> <:blob:1>"),
        ("2021-04-20 21:20 UTC :blob:", vec![], "2021-04-20 21:20 UTC <:blob:1>"),
    ];
    for (text, tags, want) in steps {
        h.router.on_concord_chat(&edit(text, tags), &h.link).await.unwrap();
        assert_eq!(shown(), want);
    }
    // An edit of the file's link alone leaves just the file.
    h.router.on_concord_chat(&h.chat(&alice, kinds::EDIT, url, vec![s(&["e", original.rumor_id()])]), &h.link).await.unwrap();
    assert_eq!(shown(), "");
    // A file that came with an edit isn't posted, and an encrypted one's link is of no use.
    let added = s(&["imeta", "url https://blossom.example/def", "m image/png", "encryption-algorithm aes-gcm"]);
    let named = [s(&["e", original.rumor_id()]), s(&["imeta", &format!("url {url}")]), added];
    h.router.on_concord_chat(&h.chat(&alice, kinds::EDIT, &format!("look\n{url}\nhttps://blossom.example/def"), named.to_vec()), &h.link).await.unwrap();
    assert_eq!(shown(), "look\n📎 image (couldn't be bridged)");
}

#[tokio::test]
async fn only_the_newest_messages_are_remembered_for_their_edits() {
    let h = harness_with(|o, _| o.bridge_edits = true);
    let carried = |i: usize| Carried { tags: vec![], files: vec![i.to_string()], ..Default::default() };
    for i in 0..=REMEMBERED {
        h.router.remember(&i.to_string(), carried(i));
    }
    h.router.remember("1", carried(7));
    let nothing = || Carried { tags: vec![s(&["p", "x"])], ..Default::default() };
    h.router.remember("nothing", nothing());
    let files = |id: &str| h.router.carried(id).files;
    assert_eq!((files("0"), files("1"), files("2")), (vec![], s(&["7"]), s(&["2"])));
    assert_eq!(h.router.carried.lock().unwrap().len(), REMEMBERED);
    h.router.remember("1", nothing());
    assert!(files("1").is_empty(), "an edit that leaves it nothing");

    // Nor more bytes than allowed, however few the messages.
    let tiny = Carried { tags: vec![s(&["emoji", "a", "b"]); 4_000], ..Default::default() };
    let fit = REMEMBERED_BYTES / tiny.size();
    for i in 0..=fit {
        h.router.remember(&format!("tiny{i}"), tiny.clone());
    }
    assert!(fit >= 1 && files("2").is_empty());
    assert_eq!(h.router.carried.lock().unwrap().iter().map(|(id, _)| id.clone()).collect::<Vec<_>>(), (1..=fit).map(|i| format!("tiny{i}")).collect::<Vec<_>>());
}

// ── Attachments ─────────────────────────────────────────────────────────────

#[tokio::test]
async fn rehosts_discord_attachments_with_imeta_tags() {
    let h = with_blobs();
    let cdn = "https://cdn.discordapp.com/attachments/1/2/cat.png?ex=1";
    h.blobs.blobs.lock().unwrap().insert(cdn.into(), (b"png".to_vec(), "application/octet-stream".into()));
    let msg = DiscordInboundMessage {
        content: String::new(),
        attachments: vec![DiscordAttachmentIn::new(cdn, "cat.png", 0)],
        ..discord_msg()
    };
    h.router.on_discord_message(msg, &h.link).await.unwrap();
    let opened = h.chats().pop().unwrap();
    let (stored, served) = h.blobs.uploads.lock().unwrap()[0].clone();
    assert_ne!(stored, b"png", "the plaintext never reaches Blossom");
    assert_eq!(served, "image/png", "uploaded under the plaintext's type, as Armada does");
    let sha = hex::encode(Sha256::digest(&stored));
    let url = format!("https://blossom.example/{sha}.png");
    assert_eq!(opened.rumor.content, url);
    let imeta = opened.rumor.tags.iter().find(|t| t[0] == "imeta").unwrap();
    assert_eq!(imeta[..6], ["imeta".into(), format!("url {url}"), "m image/png".into(), format!("x {sha}"), format!("size {}", stored.len()), "name cat.png".into()]);
    let parsed = concord::media::Imeta::parse(imeta).unwrap();
    assert_eq!(parsed.ox.as_deref(), Some(hex::encode(Sha256::digest(b"png")).as_str()));
    assert_eq!(concord::media::decrypt(&stored, &parsed.encryption.unwrap()).unwrap(), b"png");

    // A failed rehost keeps the CDN link so the message still bridges.
    let gone = DiscordInboundMessage {
        id: "2".into(),
        content: String::new(),
        attachments: vec![DiscordAttachmentIn::new("https://cdn.discordapp.com/gone.png", "", 0)],
        ..discord_msg()
    };
    h.router.on_discord_message(gone, &h.link).await.unwrap();
    assert_eq!(h.chats().pop().unwrap().rumor.content, "https://cdn.discordapp.com/gone.png");
}

#[tokio::test]
async fn decrypts_concord_attachments_before_handing_them_to_discord() {
    let h = with_blobs();
    let (ct, key) = concord::media::encrypt(b"secret image");
    let url = "https://blossom.example/abc";
    h.blobs.blobs.lock().unwrap().insert(url.into(), (ct, "application/octet-stream".into()));
    let imeta = vec![
        "imeta".to_string(),
        format!("url {url}"),
        "m image/png".into(),
        format!("ox {}", hex::encode(Sha256::digest(b"secret image"))),
        "encryption-algorithm aes-gcm".into(),
        format!("decryption-key {}", hex::encode(key.key)),
        format!("decryption-nonce {}", hex::encode(key.nonce)),
    ];
    let chat = h.chat(&Keys::generate(), kinds::MESSAGE, url, vec![imeta]);
    h.router.on_concord_chat(&chat, &h.link).await.unwrap();
    let sent = h.sent().pop().unwrap();
    // A media-only message is just the file, never URL plus file.
    assert_eq!(sent.content, "");
    assert_eq!(sent.files.len(), 1);
    assert_eq!(sent.files[0].data, b"secret image");
    assert_eq!(sent.files[0].name, "abc.png");
}

#[tokio::test]
async fn never_attaches_a_blob_it_cannot_decrypt() {
    let h = with_blobs();
    let url = "https://blossom.example/abc";
    h.blobs.blobs.lock().unwrap().insert(url.into(), (b"ciphertext".to_vec(), "image/png".into()));
    let imeta = s(&["imeta", "url https://blossom.example/abc", "m image/png", "encryption-algorithm chacha", "decryption-key 00"]);
    let chat = h.chat(&Keys::generate(), kinds::MESSAGE, url, vec![imeta]);
    h.router.on_concord_chat(&chat, &h.link).await.unwrap();
    let sent = h.sent().pop().unwrap();
    assert!(sent.files.is_empty());
    assert_eq!(sent.content, "📎 image (couldn't be bridged)", "a link to ciphertext is of no use");
    assert_eq!(h.blobs.downloads.load(Ordering::SeqCst), 0, "fails closed before downloading");
}

#[tokio::test]
async fn covered_files_stay_covered_both_ways() {
    let h = with_blobs();
    let cdn = "https://cdn.discordapp.com/attachments/1/2/SPOILER_cat.png?ex=1";
    h.blobs.blobs.lock().unwrap().insert(cdn.into(), (b"meow".to_vec(), "image/png".into()));
    let gone = DiscordAttachmentIn::new("https://cdn.discordapp.com/attachments/1/3/end.mp4", "end.mp4", 1 << 3);
    let msg = DiscordInboundMessage { content: "a || b".into(), attachments: vec![DiscordAttachmentIn::new(cdn, "SPOILER_cat.png", 0), gone], ..discord_msg() };
    h.router.on_discord_message(msg, &h.link).await.unwrap();
    let rumor = h.chats().pop().unwrap().rumor;
    let files = concord::media::files(&rumor.content, &rumor.tags);
    assert_eq!((files.len(), files[0].spoiler, files[0].name.as_deref()), (1, true, Some("SPOILER_cat.png")));
    // One that has only its link is covered in the text, where the text's own `||` is no mark of it.
    assert_eq!(rumor.content, format!("||https://cdn.discordapp.com/attachments/1/3/end.mp4||\na || b\n{}", files[0].url));

    let here = "https://blossom.example/1.png";
    h.blobs.blobs.lock().unwrap().insert(here.into(), (b"meow".to_vec(), "image/png".into()));
    let covered = |url: &str, more: &str| s(&["imeta", &format!("url {url}"), "m image/png", "content-warning spoiler", more]);
    let tags = vec![covered(here, "name cat.png"), covered("https://blossom.example/2.png", "name the_end.png"), s(&["imeta", "url https://blossom.example/3.pdf"])];
    let text = format!("look {here}\nhttps://blossom.example/2.png https://blossom.example/3.pdf");
    h.router.on_concord_chat(&h.chat(&Keys::generate(), kinds::MESSAGE, &text, tags), &h.link).await.unwrap();
    let sent = h.sent().pop().unwrap();
    assert_eq!(sent.files.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), ["SPOILER_cat.png"]);
    assert_eq!(sent.content, "look \n https://blossom.example/3.pdf\n📎 image (couldn't be bridged)", "its name would tell what is in it");
}

#[tokio::test]
async fn a_file_that_is_only_named_uncovers_nothing() {
    let h = with_blobs();
    let sealed = s(&["imeta", "url https://blossom.example/1", "m application/pdf", "name a`b.pdf", "encryption-algorithm chacha", "decryption-key 00"]);
    let tags = vec![sealed, s(&["imeta", "url https://blossom.example/`2.pdf"])];
    h.router.on_concord_chat(&h.chat(&Keys::generate(), kinds::MESSAGE, "it's ` and ||secret||", tags), &h.link).await.unwrap();
    // A second backtick would make code of all that is between them.
    assert_eq!(h.sent().pop().unwrap().content, "it's ` and ||secret||\n📎 a'b.pdf (couldn't be bridged)\nhttps://blossom.example/%602.pdf");
}

#[tokio::test]
async fn a_covered_file_that_armada_shows_open_is_covered_in_the_text() {
    let h = harness_with(|o, blobs| {
        o.bridge_edits = true;
        o.blobs = Some(blobs.clone() as Arc<dyn BlobPort>);
    });
    let names = ["SPOILER_end.pdf", "SPOILER_end.png", "notes.txt"];
    let attachments: Vec<_> = names.iter().map(|name| DiscordAttachmentIn::new(&format!("https://cdn.discordapp.com/{name}?ex=1"), name, 0)).collect();
    for (file, mime) in attachments.iter().zip(["application/pdf", "image/png", "text/plain"]) {
        h.blobs.blobs.lock().unwrap().insert(file.url.clone(), (file.url.clone().into(), mime.into()));
    }
    let msg = DiscordInboundMessage { content: "look".into(), attachments, ..discord_msg() };
    h.router.on_discord_message(msg.clone(), &h.link).await.unwrap();
    let rumor = h.chats().pop().unwrap().rumor;
    let files = concord::media::files(&rumor.content, &rumor.tags);
    assert_eq!(files.iter().map(|file| file.spoiler).collect::<Vec<_>>(), [true, true, false]);
    assert_eq!(rumor.content, format!("||{}||\nlook\n{}\n{}", files[0].url, files[1].url, files[2].url));

    // An edit names it again, or Armada would show it below the text, open. Discord signs
    // its links anew each time.
    let mut edit = DiscordInboundMessage { content: "look now".into(), ..msg };
    edit.attachments.iter_mut().for_each(|file| file.url = file.url.replace("ex=1", "ex=2"));
    h.router.on_discord_edit(&edit, &h.link).await.unwrap();
    assert_eq!(h.chats().pop().unwrap().rumor.content, format!("||{}||\nlook now", files[0].url));
}

#[tokio::test]
async fn a_message_without_text_is_sent_only_with_a_file() {
    let h = with_blobs();
    let here = "https://blossom.example/1.png";
    h.blobs.blobs.lock().unwrap().insert(here.into(), (b"meow".to_vec(), "image/png".into()));
    let say = |text: &str, tags| h.chat(&Keys::generate(), kinds::MESSAGE, text, tags);
    assert!(h.router.on_concord_chat(&say(" \n", vec![]), &h.link).await.unwrap().is_empty());
    let blank = format!("{here}{}", "\n".repeat(5_000));
    h.router.on_concord_chat(&say(&blank, vec![s(&["imeta", &format!("url {here}"), "m image/png"])]), &h.link).await.unwrap();
    let sent = h.sent();
    assert_eq!((sent.len(), sent[0].content.as_str(), sent[0].files.len()), (1, "", 1));
}

#[tokio::test]
async fn a_channel_is_named_on_armada() {
    let h = harness();
    h.webhooks.channels.lock().unwrap().insert("42".into(), "general".into());
    h.router.on_discord_message(DiscordInboundMessage { content: "see <#42>, not <#43>".into(), ..discord_msg() }, &h.link).await.unwrap();
    assert_eq!(h.chats()[0].rumor.content, "see #general, not <#43>");
}

#[tokio::test]
async fn a_me_message_is_an_action_on_discord() {
    let h = harness();
    let said = |text: &str| h.chat(&Keys::generate(), kinds::MESSAGE, &format!("{}{text}", concord::chat::ACTION_PREFIX), vec![]);
    for (text, shown) in [("waves ||a||", "_waves ||a||_"), ("is at a_b", "*is at a_b*"), ("a_b *c*", "a_b *c*")] {
        h.router.on_concord_chat(&said(text), &h.link).await.unwrap();
        assert_eq!(h.sent().pop().unwrap().content, shown);
    }
}

#[tokio::test]
async fn caps_imeta_download_attempts_not_successes() {
    let h = with_blobs();
    let tags: Vec<Vec<String>> = (0..50).map(|i| vec!["imeta".into(), format!("url https://dead.example/{i}")]).collect();
    let chat = h.chat(&Keys::generate(), kinds::MESSAGE, "x", tags);
    h.router.on_concord_chat(&chat, &h.link).await.unwrap();
    assert_eq!(h.blobs.downloads.load(Ordering::SeqCst), MAX_IMETA_DOWNLOADS);
}

// ── Typing ──────────────────────────────────────────────────────────────────

#[tokio::test]
async fn typing_crosses_both_ways_throttled() {
    let h = harness();
    h.router.on_discord_typing(USER, &h.link).await.unwrap();
    h.router.on_discord_typing(USER, &h.link).await.unwrap();
    assert_eq!(h.relay.published().iter().filter(|e| e.kind == Kind::Custom(kinds::WRAP_EPHEMERAL)).count(), 1);

    let alice = Keys::generate();
    h.router.on_concord_chat(&h.chat(&alice, kinds::TYPING, "", vec![]), &h.link).await.unwrap();
    h.router.on_concord_chat(&h.chat(&alice, kinds::TYPING, "", vec![]), &h.link).await.unwrap();
    assert_eq!(h.webhooks.typing.load(Ordering::SeqCst), 1);
}

// ── GIF pickers ─────────────────────────────────────────────────────────────

struct FakeKlipy {
    asked: Mutex<Vec<String>>,
    answer: Option<crate::klipy::KlipyGif>,
}

#[async_trait]
impl GifResolver for FakeKlipy {
    async fn resolve_gif(&self, page: &str, _: u64) -> Option<crate::klipy::KlipyGif> {
        self.asked.lock().unwrap().push(page.into());
        self.answer.clone()
    }
}

fn klipy(url: &str, dim: Option<(u32, u32)>) -> Arc<FakeKlipy> {
    let answer = crate::klipy::KlipyGif { url: url.into(), width: dim.map(|d| d.0), height: dim.map(|d| d.1), size: None };
    Arc::new(FakeKlipy { asked: Mutex::default(), answer: Some(answer) })
}

const REAL_GIF: &str = "https://static.klipy.com/ii/a/b/REAL.gif";

#[tokio::test]
async fn resolves_a_klipy_send_through_the_items_api_and_rehosts_the_real_gif() {
    let k = klipy(REAL_GIF, Some((300, 200)));
    let h = harness_with(|o, blobs| {
        o.blobs = Some(blobs.clone() as Arc<dyn BlobPort>);
        o.klipy = Some(k.clone() as Arc<dyn GifResolver>);
    });
    h.blobs.blobs.lock().unwrap().insert(REAL_GIF.into(), (b"GIF89a...".to_vec(), "image/gif".into()));
    // No embed: Discord can attach it later, and the slug is all the lookup needs.
    h.router.on_discord_message(DiscordInboundMessage { content: "https://klipy.com/gifs/monday-1".into(), ..discord_msg() }, &h.link).await.unwrap();
    assert_eq!(*k.asked.lock().unwrap(), ["https://klipy.com/gifs/monday-1"]);
    let opened = h.chats().pop().unwrap();
    let sha = hex::encode(Sha256::digest(b"GIF89a..."));
    assert_eq!(opened.rumor.content, format!("https://blossom.example/{sha}.gif"));
    let imeta: Vec<&Vec<String>> = opened.rumor.tags.iter().filter(|t| t[0] == "imeta").collect();
    assert_eq!(imeta.len(), 1);
    assert!(imeta[0].contains(&"m image/gif".to_string()) && imeta[0].contains(&"dim 300x200".to_string()));
    assert_eq!(h.blobs.uploads.lock().unwrap()[0].1, "image/gif");
}

#[tokio::test]
async fn links_the_real_klipy_gif_when_it_cannot_be_rehosted_and_never_rehosts_a_non_gif() {
    let k = klipy(REAL_GIF, None);
    let h = harness_with(|o, blobs| {
        o.blobs = Some(blobs.clone() as Arc<dyn BlobPort>);
        o.klipy = Some(k.clone() as Arc<dyn GifResolver>);
    });
    // The CDN serves a placeholder, not a GIF: it must not be rehosted.
    h.blobs.blobs.lock().unwrap().insert(REAL_GIF.into(), (b"<html>".to_vec(), "image/gif".into()));
    h.router.on_discord_message(DiscordInboundMessage { content: "https://klipy.com/gifs/monday-1".into(), ..discord_msg() }, &h.link).await.unwrap();
    assert!(h.blobs.uploads.lock().unwrap().is_empty());
    let opened = h.chats().pop().unwrap();
    assert_eq!(opened.rumor.content, REAL_GIF);
    assert_eq!(opened.rumor.tags.iter().find(|t| t[0] == "imeta").unwrap(), &s(&["imeta", &format!("url {REAL_GIF}"), "m image/gif"]));

    // A Klipy link inside prose is left to the ordinary path.
    k.asked.lock().unwrap().clear();
    h.router.on_discord_message(DiscordInboundMessage { id: "2".into(), content: "lol https://klipy.com/gifs/monday-1".into(), ..discord_msg() }, &h.link).await.unwrap();
    assert!(k.asked.lock().unwrap().is_empty());
}

struct ScriptedProbe {
    answer: Option<ProbeResult>,
    probed: Mutex<Vec<String>>,
}

#[async_trait]
impl Prober for ScriptedProbe {
    async fn probe(&self, url: &str) -> Option<ProbeResult> {
        self.probed.lock().unwrap().push(url.into());
        self.answer.clone()
    }
}

fn probe(answer: Option<(bool, &str)>) -> ScriptedProbe {
    ScriptedProbe { answer: answer.map(|(ok, mime)| ProbeResult { ok, mime: mime.into() }), probed: Mutex::default() }
}

#[tokio::test]
async fn gif_variants_are_probed_and_the_mp4_kept_when_none_verifies() {
    use crate::markup::resolve_gif_variant;
    let (gif_ok, dead, html) = (probe(Some((true, "image/gif"))), probe(Some((false, ""))), probe(Some((true, "text/html"))));
    assert_eq!(resolve_gif_variant("https://p", "https://cdn/x.gif", &dead).await, "https://cdn/x.gif");
    assert_eq!(resolve_gif_variant("https://tenor.com/view/x", "https://media.tenor.com/a.mp4", &gif_ok).await, "https://media.tenor.com/a.gif");
    // Never on Klipy: its CDN answers every missing rendition with a
    // placeholder GIF, so a probe that says yes proves nothing.
    assert_eq!(resolve_gif_variant("https://klipy.com/gifs/x", "https://static.klipy.com/a.mp4", &gif_ok).await, "https://static.klipy.com/a.mp4");
    // A 200 that serves html is not a gif.
    assert_eq!(resolve_gif_variant("https://tenor.com/view/x", "https://media.tenor.com/a.mp4", &html).await, "https://media.tenor.com/a.mp4");
    assert_eq!(resolve_gif_variant("https://p/x", "https://cdn/a.mp4", &dead).await, "https://cdn/a.mp4");

    // The media URL is an OpenGraph value off a page the author chose: the
    // guard's refusal must read as "no", not as an absent content type.
    let refuse = probe(None);
    let metadata = "http://169.254.169.254/latest/meta-data/x.mp4";
    assert_eq!(resolve_gif_variant("https://tenor.com/view/x", metadata, &refuse).await, metadata);
    assert_eq!(*refuse.probed.lock().unwrap(), ["http://169.254.169.254/latest/meta-data/x.gif", "https://tenor.com/view/x.gif"]);
}

// ── Threads, ordering, attachments ──────────────────────────────────────────

#[tokio::test]
async fn flattens_a_thread_reply_with_a_parent_jump_link() {
    let h = harness();
    let alice = Keys::generate();
    let parent = h.chat(&alice, kinds::MESSAGE, "parent", vec![]);
    h.router.on_concord_chat(&parent, &h.link).await.unwrap();
    let a = alice.public_key().to_hex();
    let tags = vec![
        s(&["K", "9"]), s(&["E", parent.rumor_id(), "", &a]), s(&["P", &a]),
        s(&["k", "9"]), s(&["e", parent.rumor_id(), "", &a]), s(&["p", &a]),
    ];
    let reply = h.chat(&Keys::generate(), kinds::COMMENT, "thread reply", tags);
    assert_eq!(h.router.on_concord_chat(&reply, &h.link).await.unwrap().len(), 1);
    let sent = &h.sent()[1];
    let (line, text) = sent.content.split_once('\n').unwrap();
    assert!(line.starts_with(REPLY_LINE) && line.ends_with("(https://discord.com/channels/g1/c1/9000)"), "{line}");
    assert_eq!(text, "thread reply");
    // Mapped, so reactions and deletes on the comment resolve too.
    assert!(h.rows().iter().any(|r| r.concord_rumor_id == reply.rumor_id()));
}

#[tokio::test]
async fn mirrors_concurrent_rumors_one_at_a_time_in_order() {
    let h = harness();
    let alice = Keys::generate();
    let chats: Vec<OpenedChat> = (1..=5).map(|n| h.chat(&alice, kinds::MESSAGE, &format!("msg {n}"), vec![])).collect();
    futures_util::future::join_all(chats.iter().map(|c| h.router.on_concord_chat(c, &h.link))).await;
    assert_eq!(h.sent().iter().map(|m| m.content.as_str()).collect::<Vec<_>>(), ["msg 1", "msg 2", "msg 3", "msg 4", "msg 5"]);
}

#[tokio::test]
async fn keeps_a_sender_chosen_filename_out_of_the_multipart_header() {
    let h = with_blobs();
    let url = "https://blossom.example/abc123";
    h.blobs.blobs.lock().unwrap().insert(url.into(), (b"png".to_vec(), "image/png".into()));
    let imeta = s(&["imeta", "url https://blossom.example/abc123", "m image/png", "size 3", "name ../../etc/\"passwd\r\n.png"]);
    h.router.on_concord_chat(&h.chat(&Keys::generate(), kinds::MESSAGE, "pic", vec![imeta]), &h.link).await.unwrap();
    let name = &h.sent()[0].files[0].name;
    assert!(!name.contains(['/', '"', '\r', '\n']), "{name}");
    assert!(!name.starts_with('.') && name.ends_with(".png"), "{name}");
}

#[tokio::test]
async fn a_file_is_asked_for_where_else_it_is_said_to_be() {
    let h = with_blobs();
    let (gone, there) = ("https://blossom.example/abc123", "https://other.example/abc123");
    h.blobs.blobs.lock().unwrap().insert(there.into(), (b"meow".to_vec(), "image/png".into()));
    let imeta = s(&["imeta", &format!("url {gone}"), "m image/png", &format!("fallback {there}")]);
    h.router.on_concord_chat(&h.chat(&Keys::generate(), kinds::MESSAGE, &format!("look {gone}"), vec![imeta]), &h.link).await.unwrap();
    let sent = &h.sent()[0];
    assert_eq!((sent.content.as_str(), sent.files.len()), ("look", 1));
    assert_eq!(sent.files[0].data, b"meow");
}

#[tokio::test]
async fn keeps_the_url_when_the_blob_is_too_large_to_attach() {
    let h = with_blobs();
    let url = "https://blossom.example/abc123";
    let imeta = s(&["imeta", "url https://blossom.example/abc123", "m image/gif", "size 99999999"]);
    h.router.on_concord_chat(&h.chat(&Keys::generate(), kinds::MESSAGE, url, vec![imeta]), &h.link).await.unwrap();
    let sent = &h.sent()[0];
    assert_eq!(sent.content, url);
    assert!(sent.files.is_empty());
    assert_eq!(h.blobs.downloads.load(Ordering::SeqCst), 0, "an admittedly oversized blob is not even fetched");
}

#[tokio::test]
async fn backdates_a_history_message_and_its_join() {
    let h = harness();
    let ms = 1_709_294_400_000; // 2024-03-01T12:00:00Z
    h.router.on_discord_message(DiscordInboundMessage { timestamp_ms: Some(ms), ..discord_msg() }, &h.link).await.unwrap();
    assert_eq!(h.chats()[0].ms, ms);
    let gb: StreamKey = h.client.community().current_guestbook_stream();
    let join = h.relay.published().into_iter().find(|e| e.pubkey == gb.pk).unwrap();
    assert_eq!(open_wrap(&join, &gb).unwrap().ms, ms);
}
