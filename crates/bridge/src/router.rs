//! The bidirectional message router: the only place where Discord events and
//! Concord rumors meet. Its ports (webhook sender, mapping store, profile
//! resolver, blob host) are traits so the router tests offline; the Discord
//! adapter and Postgres store plug in at wiring time.
//!
//! Loop prevention, both layers, lives here:
//!  1. proxy tag: never bridge a Concord rumor that carries one; never bridge a
//!     Discord message authored by our own webhooks or application.
//!  2. identity: never bridge a Concord rumor authored by one of our puppets,
//!     and never bridge a rumor we already have a mapping row for.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use concord::community::ChannelView;
use concord::edition::Citation;
use concord::drawn::is_loose;
use concord::emoji::edited_tags;
use concord::guestbook::{OwnNickname, Picture, WantedPicture};
use concord::judge::{FUTURE_HOLD_MS, Verdict, is_beyond_horizon, is_held_ahead};
use concord::kinds;
use concord::media::{self, Imeta};
use concord::times::take_times;
use nostr::prelude::Keys;
use regex::Regex;

use crate::blossom::BlobPort;
use crate::client::{ConcordClient, OpenedChat, SendChat, has_proxy_tag, now_ms, proxy_tag};
use crate::gif::{ffmpeg_available, mp4_to_gif};
use crate::imeta::{attachment_filename, mime_from_url, with_extension};
use crate::klipy::{GifResolver, klipy_item};
use crate::markup::{
    NativeEmoji, custom_emoji_tags, discord_emoji_url, draw_natively, escape_markdown, native_reaction, reaction_emoji, upgrade_gif_embed,
};
use crate::net::{Prober, SafeProber};
use crate::profiles::{Profile, ProfileResolver, fallback_profile};
use crate::auto_role::Admit;
use crate::puppets::PuppetCache;
use crate::recent::RecentIds;
use crate::store::MappingStore;
use crate::transform::{DISCORD_MAX_CHARS, Named, concord_to_discord, discord_to_concord, mentioned_pubkeys, split_capped, substituted_embed_media};
use crate::types::{
    ChannelLink, DiscordAttachmentIn, DiscordInboundMessage, DiscordMessageDelete, DiscordReaction, DiscordUserRef, EmbedIn,
    MessageMappingRow, Origin, ReactionMappingRow,
};

/// Attachment ceiling both ways (webhook upload limit for standard guilds).
pub const MAX_BLOB_BYTES: usize = 10 * 1024 * 1024;

/// How recent a refused post must be for its author to be given the bridged Role.
const ADMIT_WITHIN_MS: u64 = 10 * 60_000;

/// Download ATTEMPTS per inbound rumor. Discord accepts 10 attachments per
/// message, so anything past this could never be sent anyway — but the tag
/// count is attacker-chosen and the downloads used to run before the send was
/// attempted, which made one rumor with a few hundred `imeta` tags into a few
/// gigabytes of buffering and a few hundred outbound requests.
///
/// Counting attempts rather than successes is the whole point: a cap on
/// successes is no cap at all against URLs chosen to fail.
const MAX_IMETA_DOWNLOADS: usize = 10;

/// The places one file is asked for at: where its sender said it is, then where else.
const MAX_IMETA_SOURCES: usize = 3;

/// Total attachment bytes held in memory while assembling ONE inbound rumor.
///
/// The per-file cap and the attempt cap multiply: ten files at MAX_BLOB_BYTES
/// is 100 MB retained at once. The process this happens in also holds
/// PORTAL_SEAL_KEY, so "it eventually OOMs" is not a survivable outcome. Set
/// above Discord's own per-message ceiling: a rumor that exceeds this could not
/// have been delivered whole in any case.
const MAX_IMETA_TOTAL_BYTES: usize = 25 * 1024 * 1024;

/// Discord messages one inbound rumor may fan out into.
///
/// Each part is a webhook send AND a mapping row, so the split is the cheapest
/// amplifier in the bridge. Ten parts is 20,000 characters — far past any real
/// chat message, and a tenth of the worst case.
const MAX_DISCORD_PARTS: usize = 10;

/// Messages whose edits are drawn from what they carried, per channel at most,
/// and the bytes held of them: a rumor may be nothing but tiny `emoji` tags.
const REMEMBERED: usize = 100;
const REMEMBERED_BYTES: usize = 1024 * 1024;

/// Inbound rumors allowed to queue for one bridged channel before new ones are
/// dropped. Deep enough that a legitimate burst or a catch-up backfill never
/// touches it; shallow enough that a flood cannot grow the heap without bound.
const MAX_QUEUED_CHATS: usize = 200;

/// The most posts dated ahead that wait for their time at once.
const MAX_AHEAD: usize = 100;

/// Minimum gap between forwarded typing signals, per direction key.
const TYPING_THROTTLE: Duration = Duration::from_secs(4);

/// Deletions kept of what isn't mirrored, or not yet.
const EARLY_MAX: usize = 1_000;

/// The most chats held per channel, per author, and in bytes (CORD-03 §1's
/// caps on held posts): those dated furthest from now go first.
const HELD_PER_CHANNEL: usize = 500;
const HELD_PER_AUTHOR: usize = 50;
const HELD_BYTES: usize = 4 * 1024 * 1024;

/// How often a router looks whether what Armada judges by moved.
const REJUDGE_EVERY: Duration = Duration::from_secs(5);

/// Chats Armada's readers hold, to judge again as the ledger, Roster or
/// Guestbook moves (CORD-03 §1).
#[derive(Default)]
struct Held {
    chats: Vec<OpenedChat>,
    bytes: usize,
}

impl Held {
    fn keep(&mut self, chat: &OpenedChat) {
        if self.chats.iter().any(|c| c.rumor.id == chat.rumor.id) {
            return;
        }
        self.bytes += chat.rumor.content.len();
        self.chats.push(chat.clone());
        let now = now_ms();
        while self.chats.len() > HELD_PER_CHANNEL || self.bytes > HELD_BYTES || self.chats.iter().filter(|c| c.author() == chat.author()).count() > HELD_PER_AUTHOR {
            let author_full = self.chats.iter().filter(|c| c.author() == chat.author()).count() > HELD_PER_AUTHOR;
            let furthest = self
                .chats
                .iter()
                .enumerate()
                .filter(|(_, c)| !author_full || c.author() == chat.author())
                .max_by_key(|(_, c)| c.ms.abs_diff(now))
                .map(|(i, _)| i);
            let Some(i) = furthest else { break };
            let gone = self.chats.remove(i);
            self.bytes -= gone.rumor.content.len();
        }
    }
}

/// Discord's "Missing Permissions" (50013): the bot lacks a permission the
/// operation needed — for the bridge, almost always Manage Webhooks on the
/// mirrored channel. A distinct error so the manager can tell the owner
/// instead of silently retrying a send that will never land.
#[derive(Debug, thiserror::Error)]
#[error("the bot is missing a Discord permission: {0}")]
pub struct MissingPermissions(pub String);

pub fn is_missing_permissions(error: &anyhow::Error) -> bool {
    error.chain().any(|e| e.is::<MissingPermissions>())
}

#[derive(Clone, Debug)]
pub struct FileUpload {
    pub name: String,
    pub data: Vec<u8>,
}

/// One persona post through the channel's webhook.
#[derive(Clone, Debug, Default)]
pub struct WebhookMessage {
    pub username: String,
    pub avatar_url: Option<String>,
    pub content: String,
    pub files: Vec<FileUpload>,
}

#[async_trait]
pub trait WebhookSender: Send + Sync {
    /// Post as the given persona; returns the created Discord message id.
    async fn send(&self, link: &ChannelLink, message: WebhookMessage) -> anyhow::Result<String>;
    /// Remove a bridged message (webhook delete; bot delete for user posts).
    async fn delete(&self, link: &ChannelLink, discord_message_id: &str) -> anyhow::Result<()>;
    /// Edit a webhook-authored mirror in place.
    async fn edit(&self, link: &ChannelLink, discord_message_id: &str, content: &str) -> anyhow::Result<()>;
    /// React as the bot account (webhooks cannot react).
    async fn react(&self, link: &ChannelLink, discord_message_id: &str, emoji: &str) -> anyhow::Result<()>;
    /// Remove the bot's own reaction.
    async fn unreact(&self, link: &ChannelLink, discord_message_id: &str, emoji: &str) -> anyhow::Result<()>;
    /// Show the bot's typing indicator in the channel (lasts ~10 s on Discord).
    async fn send_typing(&self, link: &ChannelLink) -> anyhow::Result<()>;
    /// The text a mirror shows now, where it can be read back.
    async fn content(&self, _link: &ChannelLink, _discord_message_id: &str) -> anyhow::Result<Option<String>> {
        Ok(None)
    }
    /// The server's own emoji of this name, when it has one anyone there may use.
    fn server_emoji(&self, _link: &ChannelLink, _name: &str) -> Option<NativeEmoji> {
        None
    }
    /// What the channel of this id is called, where that is known.
    fn channel_name(&self, _id: &str) -> Option<String> {
        None
    }
    /// What the server's role of this id is called, where that is known.
    fn role_name(&self, _guild_id: &str, _id: &str) -> Option<String> {
        None
    }
}

/// What a mirrored message carried that an edit of it leaves out: an edit
/// brings its text, and an Armada one only the emoji of that. Lost with a
/// restart: a later edit then names the message's files by their links again.
#[derive(Clone, Default)]
struct Carried {
    /// An Armada message's `emoji` and `imeta` tags, as its edits so far leave
    /// them.
    tags: Vec<Vec<String>>,
    /// Links its text doesn't name, since what they lead to crossed as a file.
    files: Vec<String>,
    /// Those of a Discord message's files whose link on Armada its text does name,
    /// covered, and that.
    covered: Vec<(String, String)>,
}

impl Carried {
    /// Bytes held, about: a short string costs more to keep than to spell.
    fn size(&self) -> usize {
        let covered = self.covered.iter().flat_map(|(was, is)| [was, is]);
        self.tags.iter().flatten().chain(&self.files).chain(covered).map(|s| s.len() + 48).sum()
    }
}

/// One of a few places, given back when dropped.
struct Place<'a>(&'a AtomicUsize);

impl<'a> Place<'a> {
    fn take(places: &'a AtomicUsize, most: usize) -> Option<Self> {
        let place = Place(places);
        (places.fetch_add(1, Ordering::SeqCst) < most).then_some(place)
    }
}

impl Drop for Place<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Whether `chat` is dated ahead, and so waits for its time before it is mirrored.
pub fn waits(chat: &OpenedChat) -> bool {
    is_held_ahead(chat.kind(), chat.ms, now_ms())
}

/// A deletion of what isn't mirrored: the rumor it names, by whom, and the authority they
/// cite.
struct Early {
    target: String,
    deleter: String,
    citation: Option<Citation>,
}

impl Early {
    /// What the deletion `chat` names, one by one.
    fn of(chat: &OpenedChat) -> impl Iterator<Item = Early> {
        let citation = Citation::from_tags(chat.tags());
        deletes(chat).map(move |target| Early { target: target.to_owned(), deleter: chat.author().to_owned(), citation: citation.clone() })
    }
}

/// The rumors a deletion names.
fn deletes(chat: &OpenedChat) -> impl Iterator<Item = &str> {
    chat.tags().iter().filter(|t| t.first().is_some_and(|n| n == "e") && t.get(1).is_some_and(|v| concord::is_hex64(v))).map(|t| t[1].as_str())
}

/// A Discord CDN link without its signature, which each payload renews.
fn unsigned(url: &str) -> &str {
    url.split_once('?').map_or(url, |(path, _)| path)
}

/// How a reply's first line starts: it names the message the reply answers
/// ([`BridgeRouter::reply_line`]).
pub const REPLY_LINE: &str = "-# ↪ Replying to ";

/// Mentions named per message, at most: each may be a profile lookup.
const NAMED_MENTIONS_MAX: usize = 20;

/// `text` on one line, as a Discord subtext line must be.
fn one_line(text: &str) -> String {
    text.chars().map(|c| if c == '\n' || c == '\r' { ' ' } else { c }).collect()
}

/// The links that a message's text on Discord goes without, those of what is
/// `posted` with it, and the lines that stand for its `files` that aren't. Of
/// those, an encrypted one's link is of no use there, and a covered one's would
/// be shown with a preview, as its name would tell what is in it. No line has a
/// backtick, which would end code begun in the text.
fn without_files(content: &str, files: &[Imeta], posted: &[String]) -> (Vec<String>, Vec<String>) {
    let mut links = posted.to_vec();
    let mut lines = Vec::new();
    for file in files.iter().filter(|file| !posted.contains(&file.url)) {
        if file.encryption.is_some() || file.spoiler {
            let kind = file.mime.as_deref().and_then(|mime| mime.split('/').next()).filter(|kind| matches!(*kind, "image" | "video" | "audio"));
            let name = file.name.as_deref().map(str::trim).filter(|name| !name.is_empty() && !file.spoiler).or(kind).unwrap_or("file");
            lines.push(format!("📎 {} (couldn't be bridged)", one_line(&escape_markdown(&name.replace('`', "'")))));
            links.push(file.url.clone());
        } else if !content.contains(&file.url) {
            lines.push(file.url.replace('`', "%60"));
        }
    }
    let more = lines.len().saturating_sub(MAX_IMETA_DOWNLOADS);
    lines.truncate(MAX_IMETA_DOWNLOADS);
    lines.extend((more > 0).then(|| format!("📎 {more} more on Armada")));
    (links, lines)
}

/// What identifies our own posts on Discord, for echo suppression. The webhook
/// set grows as the adapter creates webhooks, so it is shared, not copied.
#[derive(Clone, Default)]
pub struct SelfIds {
    pub application_id: String,
    pub webhook_ids: Arc<RwLock<HashSet<String>>>,
}

#[derive(Clone)]
pub struct RouterOptions {
    /// Kind 3302 is not frozen in the CORDs yet; off by default.
    pub bridge_edits: bool,
    /// When set, attachments rehost through Blossom instead of rotting CDN links.
    pub blobs: Option<Arc<dyn BlobPort>>,
    /// Resolves Klipy GIF-picker sends to their real GIF (KLIPY_API_KEY).
    pub klipy: Option<Arc<dyn GifResolver>>,
    /// Probes GIF variants; always the guarded prober outside tests.
    pub prober: Arc<dyn Prober>,
    /// Gives a puppet the bridged Role (`/bridge role`), when set.
    pub admit: Option<Arc<dyn Admit>>,
}

impl Default for RouterOptions {
    fn default() -> Self {
        RouterOptions { bridge_edits: false, blobs: None, klipy: None, prober: Arc::new(SafeProber), admit: None }
    }
}

pub struct BridgeRouter {
    client: Arc<ConcordClient>,
    puppets: PuppetCache,
    store: Arc<dyn MappingStore>,
    webhooks: Arc<dyn WebhookSender>,
    profiles: Arc<dyn ProfileResolver>,
    self_ids: SelfIds,
    options: RouterOptions,
    /// discord user id -> the "Guestbook epoch|name|avatar" its puppet's
    /// Nickname was last seen to show.
    named_puppets: Mutex<HashMap<String, String>>,
    /// `<discord user id>:<root epoch>` whose puppet's Join was seen to this run.
    joined_puppets: Mutex<HashSet<String>>,
    /// The bridged Role last given, or found held, for the awaiting notice.
    admitted_role: Mutex<Option<String>>,
    /// Discord channels already told why their posts don't reach Armada.
    refusals_noticed: Mutex<HashSet<String>>,
    /// direction key -> last forwarded typing signal.
    last_typing: Mutex<HashMap<String, Instant>>,
    /// Serialises inbound rumors; see [`BridgeRouter::on_concord_chat`].
    chat_queue: tokio::sync::Mutex<()>,
    queued: AtomicUsize,
    /// How many posts dated ahead wait for their time.
    ahead: AtomicUsize,
    stopped: tokio::sync::watch::Sender<bool>,
    /// What Armada holds, judged again as things move.
    held: Mutex<Held>,
    /// What the newest mirrored messages carried, by rumor id, for their edits.
    carried: Mutex<VecDeque<(String, Carried)>>,
    /// The newest deletions of what isn't mirrored: a relay may send one before its post,
    /// and a held post may be deleted before it stands.
    early: Mutex<VecDeque<Early>>,
    /// The Discord messages deleted last, one of which may still be on its way to Armada.
    gone: Mutex<RecentIds>,
}

/// Judge `router`'s held chats again whenever its client's reading of the
/// Control Plane or the Guestbook moves, for as long as the router lives.
pub fn rejudge_on_change(router: std::sync::Weak<BridgeRouter>, link: ChannelLink) -> crate::client::TaskGuard {
    crate::client::TaskGuard::spawn(async move {
        let mut seen = router.upgrade().map(|r| r.client.reading_mark());
        loop {
            tokio::time::sleep(REJUDGE_EVERY).await;
            let Some(router) = router.upgrade() else { return };
            let mark = router.client.reading_mark();
            if seen != Some(mark) && router.holds() {
                router.rejudge_held(&link).await;
            }
            seen = Some(mark);
        }
    })
}

fn first_tag_value<'a>(tags: &'a [Vec<String>], name: &str) -> Option<&'a str> {
    tags.iter().find(|t| t.first().is_some_and(|n| n == name) && t.get(1).is_some_and(|v| !v.is_empty())).map(|t| t[1].as_str())
}

impl BridgeRouter {
    pub fn new(
        client: Arc<ConcordClient>,
        puppets: PuppetCache,
        store: Arc<dyn MappingStore>,
        webhooks: Arc<dyn WebhookSender>,
        profiles: Arc<dyn ProfileResolver>,
        self_ids: SelfIds,
        options: RouterOptions,
    ) -> Self {
        BridgeRouter {
            client,
            puppets,
            store,
            webhooks,
            profiles,
            self_ids,
            options,
            named_puppets: Mutex::default(),
            joined_puppets: Mutex::default(),
            admitted_role: Mutex::default(),
            refusals_noticed: Mutex::default(),
            last_typing: Mutex::default(),
            chat_queue: tokio::sync::Mutex::new(()),
            queued: AtomicUsize::new(0),
            ahead: AtomicUsize::new(0),
            stopped: tokio::sync::watch::Sender::new(false),
            held: Mutex::default(),
            carried: Mutex::default(),
            early: Mutex::default(),
            gone: Mutex::new(RecentIds::new(EARLY_MAX)),
        }
    }

    /// No more messages are mirrored, not even one on its way: the bridge has stopped, and
    /// one started again in its place mirrors what this one hasn't.
    pub fn stop(&self) {
        self.stopped.send_replace(true);
    }

    fn is_stopped(&self) -> bool {
        *self.stopped.borrow()
    }

    fn carried(&self, rumor_id: &str) -> Carried {
        let carried = self.carried.lock().unwrap_or_else(|e| e.into_inner());
        carried.iter().find(|(id, _)| id == rumor_id).map(|(_, c)| c.clone()).unwrap_or_default()
    }

    /// Remember what a mirrored message carries, where edits cross at all.
    fn remember(&self, rumor_id: &str, mut now: Carried) {
        if !self.options.bridge_edits {
            return;
        }
        now.tags.retain(|t| t.first().is_some_and(|n| n == "emoji" || n == "imeta"));
        let mut carried = self.carried.lock().unwrap_or_else(|e| e.into_inner());
        carried.retain(|(id, _)| id != rumor_id);
        if now.size() == 0 {
            return;
        }
        carried.push_back((rumor_id.to_owned(), now));
        while carried.len() > REMEMBERED || carried.iter().map(|(_, c)| c.size()).sum::<usize>() > REMEMBERED_BYTES {
            carried.pop_front();
        }
    }

    /// Judge what Armada held again: what stands now is mirrored as a late
    /// arrival (CORD-03 §1), what doesn't stays held, and a banned author's
    /// is let go.
    pub async fn rejudge_held(&self, link: &ChannelLink) {
        let held = std::mem::take(&mut *self.held.lock().unwrap_or_else(|e| e.into_inner()));
        for chat in held.chats {
            if let Err(error) = self.on_concord_chat(&chat, link).await {
                tracing::debug!(rumor = %&chat.rumor_id()[..8], error = %format!("{error:#}"), "a held post failed");
            }
        }
    }

    fn holds(&self) -> bool {
        !self.held.lock().unwrap_or_else(|e| e.into_inner()).chats.is_empty()
    }

    pub fn client(&self) -> &Arc<ConcordClient> {
        &self.client
    }

    /// Whether `key` may forward a typing signal now; records it if so.
    fn typing_allowed(&self, key: String) -> bool {
        let mut last = self.last_typing.lock().unwrap_or_else(|e| e.into_inner());
        if last.get(&key).is_some_and(|at| at.elapsed() < TYPING_THROTTLE) {
            return false;
        }
        last.insert(key, Instant::now());
        true
    }

    /// Name the puppet as on Discord, avatar and all, by its own Nickname in
    /// the community (CORD-04 §10): sealed on the Guestbook, the picture
    /// encrypted on Blossom, so nothing about the person is published outside
    /// it. Written when the Discord name or avatar changed, so an Armada
    /// moderator's rename stands until one does, and carried onto a
    /// Refounding's new epoch. Failure is tolerable (the message still
    /// bridges): it's tried again on the puppet's next message.
    async fn sync_puppet_nickname(&self, author: &DiscordUserRef, keys: &Keys) -> anyhow::Result<()> {
        let live = self.client.community().current_guestbook_stream().pk_hex();
        let fingerprint = format!("{live}|{}|{}", author.display, author.avatar_url.as_deref().unwrap_or(""));
        if self.named_puppets.lock().unwrap_or_else(|e| e.into_inner()).get(&author.id) == Some(&fingerprint) {
            return Ok(());
        }
        let pk = keys.public_key().to_hex();
        let nick = concord::guestbook::nickname_from(&author.display);
        let avatar = self.puppet_avatar(author).await;
        let ox = avatar.as_ref().map(|(image, _)| media::sha256_hex(image));
        let wanted = match (&author.avatar_url, &ox) {
            (None, _) => WantedPicture::None,
            (Some(_), Some(ox)) => WantedPicture::Image(ox),
            (Some(_), None) => WantedPicture::Keep,
        };
        let Some(mut decision) = self.client.own_nickname(&pk, &nick, wanted) else { return Ok(()) };
        let upload = match (&decision, avatar) {
            (OwnNickname::Write { keep: None }, Some(avatar)) => Some(avatar),
            _ => None,
        };
        let mut picture = None;
        if let Some((image, mime)) = upload {
            match self.upload_picture(&image, &mime, keys).await {
                Ok(uploaded) => picture = Some(uploaded),
                // The standing picture stays, rather than the puppet unnamed.
                Err(error) => {
                    tracing::warn!(user = %author.id, error = %format!("{error:#}"), "puppet picture upload failed");
                    decision = self.client.own_nickname(&pk, &nick, WantedPicture::Keep).unwrap_or(OwnNickname::Stands);
                }
            }
        }
        match decision {
            OwnNickname::Stands => {}
            OwnNickname::Barred => tracing::debug!(user = %author.id, "the puppet may not name itself in this community"),
            OwnNickname::Carry(rumor) => {
                self.client.publish_guestbook(&rumor, keys).await?;
            }
            OwnNickname::Write { keep } => {
                let rumor = concord::guestbook::nickname(&pk, &pk, &nick, now_ms(), None, picture.or(keep).as_ref());
                self.client.publish_guestbook(&rumor, keys).await?;
            }
        }
        self.named_puppets.lock().unwrap_or_else(|e| e.into_inner()).insert(author.id.clone(), fingerprint);
        Ok(())
    }

    /// Name the puppet of a message's author. One read back from Discord's history has
    /// their account's name and avatar, not those they go by on the server: it names only
    /// whom nothing names yet.
    async fn name_author(&self, msg: &DiscordInboundMessage, keys: &Keys) {
        if msg.timestamp_ms.is_some() && self.client.nickname(&keys.public_key().to_hex()).is_some() {
            return;
        }
        if let Err(error) = self.sync_puppet_nickname(&msg.author, keys).await {
            tracing::warn!(user = %msg.author.id, error = %format!("{error:#}"), "puppet Nickname publish failed");
        }
    }

    /// The puppet's Discord avatar as an image for its picture: `None` with no
    /// Blossom to put it on, or when it won't fetch as a small image.
    async fn puppet_avatar(&self, author: &DiscordUserRef) -> Option<(Vec<u8>, String)> {
        let blobs = self.options.blobs.as_ref()?;
        let url = author.avatar_url.as_deref()?;
        let sized = format!("{url}{}size=256", if url.contains('?') { '&' } else { '?' });
        match blobs.download(&sized, concord::guestbook::PICTURE_WRITE_MAX_BYTES).await {
            Ok((image, mime)) => {
                let mime = if mime == "application/octet-stream" { mime_from_url(url).map(str::to_owned).unwrap_or(mime) } else { mime };
                mime.starts_with("image/").then_some((image, mime))
            }
            Err(error) => {
                tracing::debug!(user = %author.id, error = %format!("{error:#}"), "couldn't fetch a puppet's avatar");
                None
            }
        }
    }

    /// Encrypt an image as a Community's icon is and put it on Blossom, as a
    /// Nickname's picture (CORD-04 §10).
    async fn upload_picture(&self, image: &[u8], mime: &str, author: &Keys) -> anyhow::Result<Picture> {
        let blobs = self.options.blobs.as_ref().ok_or_else(|| anyhow::anyhow!("no Blossom server"))?;
        let (ciphertext, key) = media::encrypt(image);
        let uploaded = blobs.upload(&ciphertext, mime, author).await?;
        let (x, ox) = (media::sha256_hex(&ciphertext), media::sha256_hex(image));
        Ok(Picture::new(&with_extension(&uploaded.url, mime), mime, &x, &ox, &key, &[]))
    }

    /// Guestbook join (kind 3306) when a puppet speaks and the Guestbook holds
    /// no standing state of theirs, so bridged users show in the Armada member
    /// list: never over a Join, never over a moderator's Kick, and restored
    /// for one a Refounding's snapshot left out (`ensure_joined`). Backdated to
    /// the message for history imports. Looked at once per root epoch a run;
    /// a failure is retried on the puppet's next message.
    async fn publish_puppet_join(&self, discord_user_id: &str, keys: &Keys, ms: Option<u64>) {
        let key = format!("{discord_user_id}:{}", self.client.community().root_epoch);
        if self.joined_puppets.lock().unwrap_or_else(|e| e.into_inner()).contains(&key) {
            return;
        }
        match self.client.ensure_joined(ms.unwrap_or_else(now_ms), Some(keys)).await {
            Ok(_) => {
                self.joined_puppets.lock().unwrap_or_else(|e| e.into_inner()).insert(key);
            }
            Err(error) => tracing::warn!(user = discord_user_id, error = %format!("{error:#}"), "guestbook join failed"),
        }
    }

    /// Give the puppet the bridged Role, when a recent post of theirs was
    /// refused for want of one. Only recent: a history copy or a catch-up
    /// replays old posts that are refused just the same, and a Grant for every
    /// member who ever posted would be a Control Plane edition each.
    async fn admit(&self, link: &ChannelLink, puppet_pk: &str, ms: Option<u64>) -> Option<String> {
        if ms.is_some_and(|t| now_ms().saturating_sub(t) > ADMIT_WITHIN_MS) {
            return None;
        }
        let role = self.options.admit.as_ref()?.admit(link, puppet_pk).await?;
        *self.admitted_role.lock().unwrap_or_else(|e| e.into_inner()) = Some(role.clone());
        Some(role)
    }

    /// Say once, in the Discord channel, why its posts aren't reaching Armada.
    /// Silent refusal let a Discord channel talk into nothing while every
    /// message looked delivered. Once per channel per process: a restart may
    /// say it again, which beats never.
    async fn notice_refusal(&self, link: &ChannelLink, refused: &crate::client::PostRefused) {
        let admitted = self.admitted_role.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let (key, content) = if let Some(role) = admitted.filter(|_| refused.awaiting || refused.channel_wide) {
            (
                format!("admitted:{}", link.discord_channel_id),
                format!(
                    "Discord members are given the {role} role on Armada as they post here. Where the community approves members before they post, \
                     each one's messages go through once their Armada writer key arrives from a moderator's app; until then they stay on Discord."
                ),
            )
        } else if refused.channel_wide {
            (link.discord_channel_id.clone(), format!("Messages from this channel aren't reaching Armada: {refused}. Armada messages still arrive here."))
        } else if refused.awaiting {
            (
                format!("awaiting:{}", link.discord_channel_id),
                "The Armada community approves members before they post. Messages from Discord members it hasn't approved yet don't reach it; \
                 an Armada moderator can approve them under Awaiting approval, where they're listed by their Discord name, and their messages go through from then on."
                    .to_owned(),
            )
        } else {
            return;
        };
        if !self.refusals_noticed.lock().unwrap_or_else(|e| e.into_inner()).insert(key) {
            return;
        }
        let message = WebhookMessage { username: "Armada Bridge".into(), content, ..Default::default() };
        if let Err(error) = self.webhooks.send(link, message).await {
            tracing::warn!(channel = %link.discord_channel_id, error = %format!("{error:#}"), "couldn't post the one-way notice");
        }
    }

    /// Whether a puppet's write of `kind` would not stand in Armada, so isn't
    /// sent: a reaction or deletion in a Locked channel from a member without
    /// a writer key, an edit in a read-only one.
    async fn refused(&self, channel: &ChannelView, author: &Keys, kind: u16, link: &ChannelLink) -> bool {
        let Some(refused) = self.client.refusal(channel, author, kind).await else { return false };
        tracing::debug!(channel = %link.discord_channel_id, kind, reason = %refused, "not bridging to Armada");
        self.notice_refusal(link, &refused).await;
        true
    }

    /// How an Armada member is shown on Discord: their profile, under the
    /// Nickname they go by in this community when they have one (CORD-04 §10).
    async fn author_profile(&self, pk: &str) -> Profile {
        let mut profile = self.profiles.resolve(pk).await.unwrap_or_else(|_| fallback_profile(pk));
        if let Some(nickname) = self.client.nickname(pk) {
            profile.name = nickname;
        }
        profile
    }

    fn channel(&self, link: &ChannelLink) -> Option<ChannelView> {
        self.client.channel(&link.concord_channel_id_hex)
    }

    /// Discord TYPING_START -> ephemeral kind 23311 from the user's puppet,
    /// throttled per user and channel to Armada's own publisher cadence.
    pub async fn on_discord_typing(&self, user_id: &str, link: &ChannelLink) -> anyhow::Result<()> {
        if !link.enabled {
            return Ok(());
        }
        let Some(channel) = self.channel(link) else { return Ok(()) };
        if !self.typing_allowed(format!("d:{}:{user_id}", link.discord_channel_id)) {
            return Ok(());
        }
        let puppet = self.puppets.get(user_id)?;
        if self.client.is_banned(&puppet.pk) {
            return Ok(());
        }
        self.client.send_typing(&channel, &puppet.keys, now_ms()).await
    }

    /// Discord -> Concord. Returns the rumor id, or `None` when skipped.
    pub async fn on_discord_message(&self, msg: DiscordInboundMessage, link: &ChannelLink) -> anyhow::Result<Option<String>> {
        if !link.enabled {
            return Ok(None);
        }
        // Layer 1: our own webhook posts and application messages never bounce back.
        if msg.webhook_id.as_ref().is_some_and(|id| self.self_ids.webhook_ids.read().unwrap_or_else(|e| e.into_inner()).contains(id)) {
            return Ok(None);
        }
        if msg.application_id.as_ref().is_some_and(|id| !id.is_empty() && *id == self.self_ids.application_id) {
            return Ok(None);
        }
        // Other bots are skipped by default to avoid bot loops.
        if msg.author.bot {
            return Ok(None);
        }
        // Deleted, or key not held: nothing to do.
        let Some(channel) = self.channel(link) else { return Ok(None) };

        let puppet = self.puppets.get(&msg.author.id)?;
        // A read-only Armada channel takes posts only from its writers: a
        // puppet without a writer key would be held from every reader.
        // Checked before any upload, which would be wasted work.
        if let Some(refused) = self.client.refusal(&channel, &puppet.keys, kinds::MESSAGE).await {
            tracing::debug!(channel = %link.discord_channel_id, reason = %refused, "not bridging to Armada");
            let admitted = if refused.awaiting || refused.channel_wide { self.admit(link, &puppet.pk, msg.timestamp_ms).await } else { None };
            // Joined, and named as on Discord, so Armada's moderators find
            // them among the members awaiting approval.
            if refused.awaiting || admitted.is_some() {
                self.publish_puppet_join(&msg.author.id, &puppet.keys, None).await;
                self.name_author(&msg, &puppet.keys).await;
            }
            self.notice_refusal(link, &refused).await;
            return Ok(None);
        }
        let mut tags = vec![proxy_tag(&msg.guild_id, &msg.channel_id, &msg.id)];
        tags.extend(custom_emoji_tags(&msg.content));
        let source = match self.klipy_gif(&msg, &puppet.keys, &mut tags).await {
            Some(source) => source,
            None => {
                let upgraded = upgrade_gif_embed(msg.clone(), self.options.prober.as_ref()).await;
                self.transcoded_gif_fallback(upgraded, &puppet.keys, &mut tags).await
            }
        };
        self.tag_embed_media(&source, &mut tags);
        let attachments = self.rehost_attachments(&source, &puppet.keys, &mut tags).await;
        let mut carried = Carried::default();
        for (was, now) in source.attachments.iter().zip(&attachments).filter(|(was, now)| was.url != now.url) {
            let was = unsigned(&was.url).to_owned();
            if now.covered { carried.covered.push((was, now.url.clone())) } else { carried.files.push(was) }
        }
        let (content, times) = self.armada_text(&DiscordInboundMessage { attachments, ..source });
        if content.is_empty() {
            return Ok(None);
        }
        tags.extend(times);

        self.publish_puppet_join(&msg.author.id, &puppet.keys, msg.timestamp_ms).await;
        self.name_author(&msg, &puppet.keys).await;
        if let Some(reference) = &msg.referenced_message_id {
            // NIP-C7 inline quote-reply naming the mapped rumor and its author.
            // An unmapped reference (pre-bridge history) degrades to a bare message.
            if let Some(target) = self.store.by_discord_id(reference).await?.into_iter().next() {
                let author_pk = match target.origin {
                    Origin::Discord => self.puppets.get(&target.author_ref)?.pk,
                    Origin::Concord => target.author_ref.clone(),
                };
                tags.push(vec!["q".into(), target.concord_rumor_id.clone(), String::new(), author_pk]);
            }
        }

        // Its files may have taken a while.
        if self.is_gone(&msg.id) || self.is_stopped() {
            return Ok(None);
        }
        let send = SendChat { content, author: &puppet.keys, kind: kinds::MESSAGE, tags, ms: msg.timestamp_ms };
        let (rumor, _) = self.client.send_chat(&channel, send).await?;
        self.store
            .insert(&MessageMappingRow {
                discord_message_id: msg.id.clone(),
                discord_channel_id: msg.channel_id.clone(),
                concord_rumor_id: rumor.id.clone(),
                concord_channel_id: link.concord_channel_id_hex.clone(),
                community_id: link.community_id.clone(),
                origin: Origin::Discord,
                author_ref: msg.author.id.clone(),
                part_index: 0,
            })
            .await?;
        self.remember(&rumor.id, carried);
        // Deleted since: its deletion found nothing to take back.
        if self.is_gone(&msg.id) {
            let DiscordInboundMessage { id, channel_id, guild_id, .. } = msg;
            self.on_discord_delete(&DiscordMessageDelete { id, channel_id, guild_id }, link).await?;
        }
        Ok(Some(rumor.id))
    }

    /// What a Discord message says on Armada, and the tags of the times in it.
    fn armada_text(&self, msg: &DiscordInboundMessage) -> (String, Vec<Vec<String>>) {
        take_times(&discord_to_concord(msg, |named| match named {
            Named::Channel(id) => self.webhooks.channel_name(id),
            Named::Role(id) => self.webhooks.role_name(&msg.guild_id, id),
        }))
    }

    fn is_gone(&self, discord_message_id: &str) -> bool {
        self.gone.lock().unwrap_or_else(|e| e.into_inner()).contains(discord_message_id)
    }

    /// Discord MESSAGE_DELETE -> kind 5 from the original author's puppet.
    /// Deleting a mirror of an Armada member's message stops at Discord: the
    /// puppet cannot (and must not) tombstone someone else's rumor.
    pub async fn on_discord_delete(&self, del: &DiscordMessageDelete, link: &ChannelLink) -> anyhow::Result<Option<String>> {
        if !link.enabled {
            return Ok(None);
        }
        // Before it is looked up: a post on its way is recorded, then looked up here.
        self.gone.lock().unwrap_or_else(|e| e.into_inner()).insert(&del.id);
        let Some(row) = self.store.by_discord_id(&del.id).await?.into_iter().next() else { return Ok(None) };
        if row.origin != Origin::Discord {
            return Ok(None);
        }
        let Some(channel) = self.channel(link) else { return Ok(None) };
        let puppet = self.puppets.get(&row.author_ref)?;
        if self.refused(&channel, &puppet.keys, kinds::DELETE, link).await {
            return Ok(None);
        }
        let tags = vec![vec!["e".into(), row.concord_rumor_id.clone()], proxy_tag(&del.guild_id, &del.channel_id, &del.id)];
        let send = SendChat { content: String::new(), author: &puppet.keys, kind: kinds::DELETE, tags, ms: None };
        let (rumor, _) = self.client.send_chat(&channel, send).await?;
        Ok(Some(rumor.id))
    }

    /// Discord MESSAGE_UPDATE -> kind 3302 from the original author's puppet.
    /// Off unless `bridge_edits`: the 3302 payload is not frozen in the CORDs.
    pub async fn on_discord_edit(&self, msg: &DiscordInboundMessage, link: &ChannelLink) -> anyhow::Result<Option<String>> {
        if !self.options.bridge_edits || !link.enabled {
            return Ok(None);
        }
        let Some(row) = self.store.by_discord_id(&msg.id).await?.into_iter().next() else { return Ok(None) };
        if row.origin != Origin::Discord {
            return Ok(None);
        }
        let Some(channel) = self.channel(link) else { return Ok(None) };
        // A file rehosted with the message still shows below an edit's text, by
        // the message's own `imeta`: named in the text too, it'd show twice. But one
        // that only the text covers is named in it, and any other has only its link.
        let Carried { files, covered, .. } = self.carried(&row.concord_rumor_id);
        let mut attachments = msg.attachments.clone();
        attachments.retain(|a| !files.iter().any(|f| f == unsigned(&a.url)));
        for a in &mut attachments {
            if let Some((_, now)) = covered.iter().find(|(was, _)| was == unsigned(&a.url)) {
                a.url = now.clone();
            }
        }
        let (content, times) = self.armada_text(&DiscordInboundMessage { attachments, ..msg.clone() });
        if content.is_empty() && msg.attachments.is_empty() {
            return Ok(None);
        }
        let puppet = self.puppets.get(&row.author_ref)?;
        if self.refused(&channel, &puppet.keys, kinds::EDIT, link).await {
            return Ok(None);
        }
        let mut tags = vec![vec!["e".into(), row.concord_rumor_id.clone()], proxy_tag(&msg.guild_id, &msg.channel_id, &msg.id)];
        tags.extend(custom_emoji_tags(&msg.content));
        tags.extend(times);
        let send = SendChat { content, author: &puppet.keys, kind: kinds::EDIT, tags, ms: None };
        let (rumor, _) = self.client.send_chat(&channel, send).await?;
        Ok(Some(rumor.id))
    }

    /// Discord MESSAGE_REACTION_ADD -> kind 7 from the reactor's puppet. Custom
    /// guild emoji carry NIP-30: content `:name:` plus an `emoji` tag with the
    /// stable CDN image, self-contained for any Armada reader.
    pub async fn on_discord_reaction(&self, reaction: &DiscordReaction, link: &ChannelLink) -> anyhow::Result<Option<String>> {
        if !link.enabled || reaction.user.bot {
            return Ok(None);
        }
        let Some(name) = reaction.emoji.name.as_deref().filter(|n| !n.is_empty()) else { return Ok(None) };
        let custom = reaction.emoji.id.as_deref();
        let content = match custom {
            Some(_) => format!(":{name}:"),
            None => name.to_owned(),
        };
        // Mapping key: unicode as-is; custom as name:id (what the bot reacts with).
        let emoji_key = match custom {
            Some(id) => format!("{name}:{id}"),
            None => name.to_owned(),
        };
        let Some(row) = self.store.by_discord_id(&reaction.message_id).await?.into_iter().next() else { return Ok(None) };
        let Some(channel) = self.channel(link) else { return Ok(None) };

        let puppet = self.puppets.get(&reaction.user.id)?;
        if self.refused(&channel, &puppet.keys, kinds::REACTION, link).await {
            return Ok(None);
        }
        if let Err(error) = self.sync_puppet_nickname(&reaction.user, &puppet.keys).await {
            tracing::warn!(user = %reaction.user.id, error = %format!("{error:#}"), "puppet Nickname publish failed");
        }
        let mut tags = vec![
            vec!["e".into(), row.concord_rumor_id.clone()],
            vec!["k".into(), kinds::MESSAGE.to_string()],
            proxy_tag(&reaction.guild_id, &reaction.channel_id, &reaction.message_id),
        ];
        if let Some(id) = custom {
            tags.push(vec!["emoji".into(), name.to_owned(), discord_emoji_url(id, reaction.emoji.animated)]);
        }
        let send = SendChat { content, author: &puppet.keys, kind: kinds::REACTION, tags, ms: None };
        let (rumor, _) = self.client.send_chat(&channel, send).await?;
        self.store
            .insert_reaction(&ReactionMappingRow {
                rumor_id: rumor.id.clone(),
                discord_message_id: reaction.message_id.clone(),
                emoji: emoji_key,
                origin: Origin::Discord,
                author_ref: reaction.user.id.clone(),
            })
            .await?;
        Ok(Some(rumor.id))
    }

    /// Discord MESSAGE_REACTION_REMOVE -> puppet kind 5 tombstoning the kind 7.
    /// The `k` tag marks it a reaction delete for Armada's fold.
    pub async fn on_discord_reaction_remove(&self, reaction: &DiscordReaction, link: &ChannelLink) -> anyhow::Result<Option<String>> {
        if !link.enabled || reaction.user.bot {
            return Ok(None);
        }
        let Some(name) = reaction.emoji.name.as_deref().filter(|n| !n.is_empty()) else { return Ok(None) };
        let emoji_key = match reaction.emoji.id.as_deref() {
            Some(id) => format!("{name}:{id}"),
            None => name.to_owned(),
        };
        let Some(row) = self.store.reaction_by_discord(&reaction.message_id, &reaction.user.id, &emoji_key).await? else {
            return Ok(None);
        };
        if row.origin != Origin::Discord {
            return Ok(None);
        }
        let Some(channel) = self.channel(link) else { return Ok(None) };
        let puppet = self.puppets.get(&reaction.user.id)?;
        if self.refused(&channel, &puppet.keys, kinds::DELETE, link).await {
            return Ok(None);
        }
        let tags = vec![
            vec!["e".into(), row.rumor_id.clone()],
            vec!["k".into(), kinds::REACTION.to_string()],
            proxy_tag(&reaction.guild_id, &reaction.channel_id, &reaction.message_id),
        ];
        let send = SendChat { content: String::new(), author: &puppet.keys, kind: kinds::DELETE, tags, ms: None };
        let (rumor, _) = self.client.send_chat(&channel, send).await?;
        self.store.delete_reaction(&row.rumor_id).await?;
        Ok(Some(rumor.id))
    }
}

impl BridgeRouter {
    /// Concord -> Discord, one rumor at a time per bridged channel. Returns the
    /// created Discord message ids (a long rumor may split).
    ///
    /// Both entry points dispatch these fire-and-forget, so without the queue
    /// they ran fully concurrently and a burst held every rumor's attachments
    /// at once — the per-rumor byte budget bounds one rumor, not N of them.
    /// Serialising also gives the mirror the ordering a channel is expected to
    /// have. Past [`MAX_QUEUED_CHATS`] new rumors are dropped: shedding load
    /// beats unbounded growth, and the relay copy is still the record.
    pub async fn on_concord_chat(&self, chat: &OpenedChat, link: &ChannelLink) -> anyhow::Result<Vec<String>> {
        // A message dated ahead waits for its time, as Armada holds it (CORD-03
        // §3); one past the hour's horizon isn't shown there at all yet, and a
        // relay will serve it again to a later catch-up when it nears.
        let now = now_ms();
        if is_beyond_horizon(chat.ms, now) {
            return Ok(vec![]);
        }
        if is_held_ahead(chat.kind(), chat.ms, now) {
            let Some(_place) = Place::take(&self.ahead, MAX_AHEAD) else { return Ok(vec![]) };
            let mut stopped = self.stopped.subscribe();
            tokio::select! {
                () = tokio::time::sleep(Duration::from_millis(chat.ms - FUTURE_HOLD_MS - now)) => {}
                _ = stopped.wait_for(|stopped| *stopped) => {}
            }
        }
        let Some(_place) = Place::take(&self.queued, MAX_QUEUED_CHATS) else {
            tracing::warn!(
                rumor = %&chat.rumor_id()[..8],
                channel = %link.discord_channel_id,
                "dropping inbound rumor: the channel's queue is full",
            );
            return Ok(vec![]);
        };
        let _turn = self.chat_queue.lock().await;
        self.dispatch_concord_chat(chat, link).await
    }

    async fn dispatch_concord_chat(&self, chat: &OpenedChat, link: &ChannelLink) -> anyhow::Result<Vec<String>> {
        if !link.enabled || self.is_stopped() {
            return Ok(vec![]);
        }
        // Layers 1 and 2: bridge-originated or already-bridged rumors never
        // bounce. The primary's own posts (confirm requests, announcements)
        // stay Armada-side; mirroring them trips Discord's webhook username
        // filter ("Discord <-> Armada Bridge Bot") and is noise regardless.
        let author = chat.author();
        if author == self.client.primary_pk()
            || has_proxy_tag(chat.tags())
            || self.puppets.is_puppet_pubkey(author)
            || self.client.is_banned(author)
        {
            return Ok(vec![]);
        }
        // What Armada's readers hold or collapse stays on Armada: a timed-out
        // member, a pause, a member denied Send Messages, or a post in a
        // read-only channel its Writers ledger doesn't stand behind. Relaying
        // it would make Discord the way around the community's moderation.
        // A reaction or deletion answers to the ledger alone, and only in a
        // Locked window (CORD-03 §1).
        // A reaction whose author lacks Add Reactions there isn't counted (CORD-04 §8).
        if chat.kind() == kinds::REACTION && self.client.folded().is_some_and(|f| concord::judge::reaction_ignored(&f, &chat.channel_id_hex, chat.author())) {
            return Ok(vec![]);
        }
        let judged = match chat.kind() {
            kinds::MESSAGE | kinds::COMMENT | kinds::EDIT | kinds::TYPING => Some(self.client.judge(chat)).filter(|v| *v != Verdict::Stands),
            kinds::REACTION | kinds::DELETE => Some(self.client.judge(chat)).filter(|v| *v == Verdict::Held),
            _ => None,
        };
        if let Some(verdict) = judged {
            tracing::debug!(rumor = %&chat.rumor_id()[..8], ?verdict, "not mirroring a post Armada doesn't show");
            // Held, not collapsed: it may stand once the ledger, Roster or
            // Guestbook moves. Signals of the moment are dropped (CORD-03 §1).
            if verdict == Verdict::Held && chat.kind() != kinds::TYPING {
                self.held.lock().unwrap_or_else(|e| e.into_inner()).keep(chat);
            }
            return Ok(vec![]);
        }
        match chat.kind() {
            kinds::TYPING => {
                // Forwarded as the bot's typing indicator, throttled per channel
                // (Discord's indicator lasts ~10 s; Armada publishes every 4 s).
                if self.typing_allowed(format!("c:{}", link.discord_channel_id)) {
                    let _ = self.webhooks.send_typing(link).await;
                }
                return Ok(vec![]);
            }
            kinds::DELETE => return self.on_concord_delete(chat, link).await.map(|_| vec![]),
            kinds::REACTION => return self.on_concord_reaction(chat, link).await.map(|_| vec![]),
            kinds::EDIT => return self.on_concord_edit(chat, link).await.map(|_| vec![]),
            // Kind 9 messages and kind 1111 thread replies both bridge; Discord
            // has no thread on our side, so comments flatten with a jump link.
            kinds::MESSAGE | kinds::COMMENT => {}
            _ => return Ok(vec![]),
        }
        if !self.store.by_rumor_id(chat.rumor_id()).await?.is_empty() || self.deleted_early(chat, link) {
            return Ok(vec![]);
        }

        let profile = self.author_profile(author).await;
        let (files, urls) = self.fetch_files(&media::files(chat.content(), chat.tags())).await;
        let mut text = self.discord_text(link, chat.content(), chat.tags(), &urls).await;
        if let Some(line) = self.reply_line(chat, link).await? {
            text = if text.is_empty() { line } else { format!("{line}\n{text}") };
        }
        // Its files may have taken a while. Once begun it is finished: with a row, it counts
        // as mirrored.
        if (text.is_empty() && files.is_empty()) || self.is_stopped() {
            return Ok(vec![]);
        }
        // Inbound length is bounded only by what NIP-44 can carry (~64 KB), and
        // an emoji drawn is longer than its name: uncapped, one publish by one
        // member becomes a flood of webhook sends and mapping rows.
        let parts = split_capped(&text, DISCORD_MAX_CHARS, MAX_DISCORD_PARTS);
        // Before the first send: an edit of a message that got only partly
        // through still needs it.
        self.remember(chat.rumor_id(), Carried { tags: chat.tags().to_vec(), files: urls, covered: vec![] });
        let mut files = Some(files);
        let mut ids = Vec::new();
        for (index, part) in parts.into_iter().enumerate() {
            let message = WebhookMessage {
                username: profile.name.clone(),
                avatar_url: profile.avatar_url.clone(),
                content: part,
                files: files.take().unwrap_or_default(),
            };
            let discord_message_id = self.webhooks.send(link, message).await?;
            self.store
                .insert(&MessageMappingRow {
                    discord_message_id: discord_message_id.clone(),
                    discord_channel_id: link.discord_channel_id.clone(),
                    concord_rumor_id: chat.rumor_id().to_owned(),
                    concord_channel_id: link.concord_channel_id_hex.clone(),
                    community_id: link.community_id.clone(),
                    origin: Origin::Concord,
                    author_ref: author.to_owned(),
                    part_index: index as i32,
                })
                .await?;
            ids.push(discord_message_id);
        }
        Ok(ids)
    }

    /// An Armada message's text as Discord shows it: times and emoji drawn as
    /// Discord's own, spoilers hidden, mentions by name, and no link to a file
    /// `posted` with it.
    async fn discord_text(&self, link: &ChannelLink, content: &str, tags: &[Vec<String>], posted: &[String]) -> String {
        let drawn = draw_natively(content, tags, |name| self.webhooks.server_emoji(link, name));
        let (links, lines) = without_files(content, &media::files(content, tags), posted);
        let names = self.discord_names(content).await;
        let text = concord_to_discord(&drawn, &links, is_loose(content, tags), |pk| names.get(pk).cloned());
        std::iter::once(text).filter(|text| !text.is_empty()).chain(lines).collect::<Vec<_>>().join("\n")
    }

    /// Kind 5 -> remove every mapped Discord part. Honored for the rumor's own
    /// author, and for a moderator hide Armada would honor: Manage Messages in
    /// the channel, a strict outrank of the author, and a citation of their
    /// Grant (CORD-03 §3). Without the outrank a moderator could erase an
    /// admin's message from Discord while it still stands on Armada.
    async fn on_concord_delete(&self, chat: &OpenedChat, link: &ChannelLink) -> anyhow::Result<()> {
        for early in Early::of(chat) {
            let target = &early.target;
            // A kind 7 tombstone: un-react on Discord once the last mirrored
            // reaction with that emoji is gone (many reactors collapse into one
            // bot reaction).
            if let Some(reaction) = self.store.reaction_by_rumor_id(target).await? {
                let own = reaction.origin == Origin::Concord && reaction.author_ref == chat.author();
                if !own && !self.may_hide(chat, reaction.origin, &reaction.author_ref, link)? {
                    continue;
                }
                self.store.delete_reaction(target).await?;
                if reaction.origin == Origin::Concord
                    && self.store.count_concord_reactions(&reaction.discord_message_id, &reaction.emoji).await? == 0
                    && let Err(error) = self.webhooks.unreact(link, &reaction.discord_message_id, &reaction.emoji).await
                {
                    tracing::warn!(message = %reaction.discord_message_id, error = %format!("{error:#}"), "discord unreact failed");
                }
                continue;
            }
            let rows = self.store.by_rumor_id(target).await?;
            let Some(first) = rows.first() else {
                let mut kept = self.early.lock().unwrap_or_else(|e| e.into_inner());
                kept.push_back(early);
                if kept.len() > EARLY_MAX {
                    kept.pop_front();
                }
                continue;
            };
            let own = first.origin == Origin::Concord && first.author_ref == chat.author();
            if !own && !self.may_hide(chat, first.origin, &first.author_ref, link)? {
                continue;
            }
            for row in &rows {
                if let Err(error) = self.webhooks.delete(link, &row.discord_message_id).await {
                    tracing::warn!(message = %row.discord_message_id, error = %format!("{error:#}"), "discord delete failed");
                }
            }
        }
        Ok(())
    }

    /// Whether `chat` (a kind 5) is a moderator hide of a rumor whose author is
    /// `author_ref` — a pubkey for Armada-origin rows, a Discord user id (whose
    /// puppet authored it) for Discord-origin ones.
    fn may_hide(&self, chat: &OpenedChat, origin: Origin, author_ref: &str, link: &ChannelLink) -> anyhow::Result<bool> {
        let author = match origin {
            Origin::Concord => author_ref.to_owned(),
            Origin::Discord => self.puppets.get(author_ref)?.pk,
        };
        Ok(self.client.may_hide(chat.author(), &author, &link.concord_channel_id_hex, Citation::from_tags(chat.tags()).as_ref()))
    }

    /// Whether `chat` was deleted before it came, by its author or a moderator.
    fn deleted_early(&self, chat: &OpenedChat, link: &ChannelLink) -> bool {
        let early = self.early.lock().unwrap_or_else(|e| e.into_inner());
        early.iter().filter(|early| early.target == chat.rumor_id()).any(|early| self.takes_back(early, chat, link))
    }

    /// Whether `deletion`, which names `chat`, is by one who may have it gone.
    fn takes_back(&self, deletion: &Early, chat: &OpenedChat, link: &ChannelLink) -> bool {
        let Early { deleter, citation, .. } = deletion;
        deleter == chat.author() || self.client.may_hide(deleter, chat.author(), &link.concord_channel_id_hex, citation.as_ref())
    }

    /// A stretch of history without what it goes on to delete, which would be public again
    /// until its deletion's turn came.
    pub fn without_deleted(&self, mut chats: Vec<OpenedChat>, link: &ChannelLink) -> Vec<OpenedChat> {
        let now = now_ms();
        let counts = |chat: &&OpenedChat| {
            chat.kind() == kinds::DELETE && !is_beyond_horizon(chat.ms, now) && !self.client.is_banned(chat.author()) && self.client.judge(chat) != Verdict::Held
        };
        let mut deletions: HashMap<String, Vec<Early>> = HashMap::new();
        for deletion in chats.iter().filter(counts).flat_map(Early::of) {
            deletions.entry(deletion.target.clone()).or_default().push(deletion);
        }
        chats.retain(|chat| !deletions.get(chat.rumor_id()).is_some_and(|of| of.iter().any(|deletion| self.takes_back(deletion, chat, link))));
        chats
    }

    /// Kind 7 -> bot reaction on the mapped Discord message.
    async fn on_concord_reaction(&self, chat: &OpenedChat, link: &ChannelLink) -> anyhow::Result<()> {
        if self.store.reaction_by_rumor_id(chat.rumor_id()).await?.is_some() || self.deleted_early(chat, link) {
            return Ok(()); // relay echo, or taken back
        }
        let Some(target) = first_tag_value(chat.tags(), "e") else { return Ok(()) };
        // Unicode maps directly; an Armada custom emoji only onto one Discord has.
        let native = || native_reaction(chat.content(), chat.tags(), |name| self.webhooks.server_emoji(link, name));
        let Some(emoji) = reaction_emoji(chat.content()).or_else(native) else { return Ok(()) };
        let rows = self.store.by_rumor_id(target).await?;
        let Some(row) = rows.iter().find(|r| r.part_index == 0).or(rows.first()) else { return Ok(()) };
        self.webhooks.react(link, &row.discord_message_id, &emoji).await?;
        self.store
            .insert_reaction(&ReactionMappingRow {
                rumor_id: chat.rumor_id().to_owned(),
                discord_message_id: row.discord_message_id.clone(),
                emoji,
                origin: Origin::Concord,
                author_ref: chat.author().to_owned(),
            })
            .await
    }

    /// Kind 3302 -> edit the webhook mirrors in place. Author-only, matching
    /// Armada's apply-phase author check. Grown messages append fresh parts;
    /// shrunk ones blank the leftovers.
    async fn on_concord_edit(&self, chat: &OpenedChat, link: &ChannelLink) -> anyhow::Result<()> {
        if !self.options.bridge_edits {
            return Ok(());
        }
        let Some(target) = first_tag_value(chat.tags(), "e") else { return Ok(()) };
        let mut rows = self.store.by_rumor_id(target).await?;
        rows.sort_by_key(|r| r.part_index);
        let Some(first) = rows.first() else { return Ok(()) };
        if first.origin != Origin::Concord || first.author_ref != chat.author() {
            return Ok(());
        }
        let mut carried = self.carried(target);
        carried.tags = edited_tags(&carried.tags, chat.tags(), chat.content());
        self.remember(target, carried.clone());
        let mut text = self.discord_text(link, chat.content(), &carried.tags, &carried.files).await;
        // A reply keeps the line naming what it answers: an edit's tags don't say.
        if let Ok(Some(shown)) = self.webhooks.content(link, &first.discord_message_id).await
            && let Some(line) = shown.lines().next().filter(|l| l.starts_with(REPLY_LINE))
        {
            text = if text.is_empty() { line.to_owned() } else { format!("{line}\n{text}") };
        }
        let parts = split_capped(&text, DISCORD_MAX_CHARS, MAX_DISCORD_PARTS);
        for (i, row) in rows.iter().enumerate() {
            // Discord takes a message without text only for its files.
            let has_files = i == 0 && !carried.files.is_empty();
            let content = parts.get(i).filter(|part| has_files || !part.is_empty()).map(String::as_str).unwrap_or("*(removed by edit)*");
            if let Err(error) = self.webhooks.edit(link, &row.discord_message_id, content).await {
                tracing::warn!(message = %row.discord_message_id, error = %format!("{error:#}"), "discord edit failed");
            }
        }
        if parts.len() > rows.len() {
            let profile = self.author_profile(chat.author()).await;
            for (i, part) in parts.iter().enumerate().skip(rows.len()) {
                let message = WebhookMessage {
                    username: profile.name.clone(),
                    avatar_url: profile.avatar_url.clone(),
                    content: part.clone(),
                    ..Default::default()
                };
                let discord_message_id = self.webhooks.send(link, message).await?;
                self.store
                    .insert(&MessageMappingRow {
                        discord_message_id,
                        discord_channel_id: link.discord_channel_id.clone(),
                        concord_rumor_id: target.to_owned(),
                        concord_channel_id: link.concord_channel_id_hex.clone(),
                        community_id: link.community_id.clone(),
                        origin: Origin::Concord,
                        author_ref: chat.author().to_owned(),
                        part_index: i as i32,
                    })
                    .await?;
            }
        }
        Ok(())
    }

    /// How Discord names each identity `content` mentions: a bridged Discord
    /// member by their own mention, which Discord shows by their name (nothing
    /// pings: `allowed_mentions` is none), an Armada member by the name they go
    /// by here. One with no name known keeps its short key.
    async fn discord_names(&self, content: &str) -> HashMap<String, String> {
        let mut names = HashMap::new();
        for pk in mentioned_pubkeys(content).into_iter().take(NAMED_MENTIONS_MAX) {
            if let Some(user) = self.puppets.discord_user_of(&pk).filter(|id| id.bytes().all(|b| b.is_ascii_digit())) {
                names.insert(pk, format!("<@{user}>"));
                continue;
            }
            let profile = self.author_profile(&pk).await;
            if profile.name != fallback_profile(&pk).name {
                names.insert(pk, format!("@{}", one_line(&escape_markdown(&profile.name))));
            }
        }
        names
    }

    /// The replied-to rumor as a line above the reply, as Discord draws a
    /// reply: who it answers, and a jump to their message. A webhook can't
    /// send a native reply, and an embed sits below the text it introduces.
    /// Kind 9 inline replies carry `q`; kind 1111 comments point at their
    /// immediate parent with lowercase `e` (thread root `E` as fallback).
    async fn reply_line(&self, chat: &OpenedChat, link: &ChannelLink) -> anyhow::Result<Option<String>> {
        let mut target = first_tag_value(chat.tags(), "q");
        if target.is_none() && chat.kind() == kinds::COMMENT {
            target = first_tag_value(chat.tags(), "e").or_else(|| first_tag_value(chat.tags(), "E"));
        }
        let Some(target) = target else { return Ok(None) };
        let rows = self.store.by_rumor_id(target).await?;
        let Some(row) = rows.iter().find(|r| r.part_index == 0).or(rows.first()) else { return Ok(None) };
        let url = format!("https://discord.com/channels/{}/{}/{}", link.discord_guild_id, row.discord_channel_id, row.discord_message_id);
        let who = match row.origin {
            // Its author's mention: Discord shows their name, and nothing pings.
            Origin::Discord if !row.author_ref.is_empty() && row.author_ref.bytes().all(|b| b.is_ascii_digit()) => format!("<@{}>", row.author_ref),
            Origin::Discord => "a message".to_owned(),
            // A kind 0 field or a Nickname, chosen by its author, in a line the
            // BRIDGE writes: unescaped, a name of `[#general](https://phishing.example)`
            // would be a link borrowing its authority.
            Origin::Concord => format!("**{}**", one_line(&escape_markdown(&self.author_profile(&row.author_ref).await.name))),
        };
        Ok(Some(format!("{REPLY_LINE}{who} · [jump]({url})")))
    }
}

static MP4_URL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\.mp4(\?|$)").unwrap());

impl BridgeRouter {
    /// A Klipy GIF-picker send, resolved to its real GIF through the Items API
    /// and rehosted on Blossom; `None` leaves the message to the generic embed
    /// path.
    ///
    /// Keyed on the content alone, not on Discord's embed: the embed can arrive
    /// in a later MESSAGE_UPDATE, and the slug in the page URL is all the lookup
    /// needs. If Blossom is absent or refuses the upload, the Klipy URL itself
    /// is still the real GIF, so it crosses tagged rather than falling back to
    /// the mp4.
    async fn klipy_gif(&self, msg: &DiscordInboundMessage, author: &Keys, tags: &mut Vec<Vec<String>>) -> Option<DiscordInboundMessage> {
        let klipy = self.options.klipy.as_ref()?;
        let page = msg.content.trim();
        klipy_item(page)?;
        let gif = klipy.resolve_gif(page, MAX_BLOB_BYTES as u64).await?;
        let dim = match (gif.width, gif.height) {
            (Some(w), Some(h)) if w > 0 && h > 0 => vec![format!("dim {w}x{h}")],
            _ => vec![],
        };
        let substituted = |media: &str| DiscordInboundMessage {
            embeds: vec![EmbedIn { url: Some(page.to_owned()), media_url: Some(media.to_owned()) }],
            ..msg.clone()
        };
        if let Some(blobs) = &self.options.blobs {
            let rehosted = async {
                let (data, _) = blobs.download(&gif.url, MAX_BLOB_BYTES).await?;
                // "GIF8": the Items API named this file, but the CDN is the one
                // that serves a placeholder for anything it cannot find.
                anyhow::ensure!(data.starts_with(b"GIF8"), "klipy served something that is not a GIF");
                let uploaded = blobs.upload(&data, "image/gif", author).await?;
                anyhow::Ok((with_extension(&uploaded.url, "image/gif"), uploaded.sha256, data.len()))
            };
            match rehosted.await {
                Ok((url, sha256, size)) => {
                    let mut imeta = vec!["imeta".into(), format!("url {url}"), "m image/gif".into(), format!("x {sha256}"), format!("size {size}")];
                    imeta.extend(dim);
                    tags.push(imeta);
                    return Some(substituted(&url));
                }
                Err(error) => tracing::warn!(error = %format!("{error:#}"), "klipy rehost failed"),
            }
        }
        let mut imeta = vec!["imeta".into(), format!("url {}", gif.url), "m image/gif".into()];
        imeta.extend(dim);
        tags.push(imeta);
        Some(substituted(&gif.url))
    }

    /// Last resort for gifv embeds with no real .gif anywhere: download the
    /// short mp4, transcode with ffmpeg, rehost on Blossom. Skipped without
    /// ffmpeg or a Blossom server; any failure keeps the mp4 URL.
    ///
    /// The transcode used to succeed and still arrive as a link, because a
    /// Blossom URL is content-addressed (`/<sha256>`) and the bytes never got an
    /// `imeta` tag. Both halves are fixed: the extension goes back on the URL,
    /// and the tag pushed here names exactly what lands in the content.
    async fn transcoded_gif_fallback(&self, msg: DiscordInboundMessage, author: &Keys, tags: &mut Vec<Vec<String>>) -> DiscordInboundMessage {
        let Some(blobs) = &self.options.blobs else { return msg };
        let Some(embed) = msg.embeds.first() else { return msg };
        let Some(media) = embed.media_url.clone().filter(|m| MP4_URL.is_match(m)) else { return msg };
        if embed.url.as_deref() != Some(msg.content.trim()) || !ffmpeg_available() {
            return msg;
        }
        let page = embed.url.clone();
        let transcoded = async {
            let (data, _) = blobs.download(&media, MAX_BLOB_BYTES).await?;
            let gif = mp4_to_gif(&data).await?;
            anyhow::ensure!(gif.len() <= MAX_BLOB_BYTES, "transcoded GIF exceeds the upload cap");
            let uploaded = blobs.upload(&gif, "image/gif", author).await?;
            anyhow::Ok((with_extension(&uploaded.url, "image/gif"), uploaded.sha256, gif.len()))
        };
        match transcoded.await {
            Ok((url, sha256, size)) => {
                tags.push(vec!["imeta".into(), format!("url {url}"), "m image/gif".into(), format!("x {sha256}"), format!("size {size}")]);
                DiscordInboundMessage { embeds: vec![EmbedIn { url: page, media_url: Some(url) }], ..msg }
            }
            Err(error) => {
                tracing::warn!(error = %format!("{error:#}"), "gif transcode fallback failed");
                msg
            }
        }
    }

    /// Tag the media URL that replaces a GIF-picker page link in the content.
    ///
    /// Without this a picker send crosses as a bare URL: no `m`, no `x`, no
    /// `size`. A URL with an imeta entry is also the only one Armada exempts
    /// from tracking-param stripping, which is what breaks a signed provider
    /// URL. Only the fields we actually know: these bytes belong to a
    /// third-party provider and are not downloaded, so there is no honest `x`
    /// or `size` to publish — the same shape Armada's own GIF picker emits.
    fn tag_embed_media(&self, msg: &DiscordInboundMessage, tags: &mut Vec<Vec<String>>) {
        let Some(url) = substituted_embed_media(msg) else { return };
        let field = format!("url {url}");
        // The transcode path already published a fuller tag for this exact URL.
        if tags.iter().any(|t| t.first().is_some_and(|n| n == "imeta") && t.contains(&field)) {
            return;
        }
        let Some(mime) = mime_from_url(url) else { return };
        tags.push(vec!["imeta".into(), field, format!("m {mime}")]);
    }

    /// Rehost Discord CDN attachments (signed URLs expire in ~24 h) on Blossom,
    /// signed by the puppet, and record NIP-92 imeta tags. Any failure falls
    /// back to the CDN link so the message still bridges.
    ///
    /// The blob is encrypted exactly as Armada's composer encrypts its own:
    /// AES-256-GCM under a fresh key and 16-byte nonce, uploaded under the
    /// plaintext's type, with the key material and `ox` in the imeta. These
    /// were uploaded in the clear once, so a sealed channel's media was
    /// readable by anyone holding the URL, or a hash of the file — the rumor
    /// was the only thing the channel key protected.
    async fn rehost_attachments(&self, msg: &DiscordInboundMessage, author: &Keys, tags: &mut Vec<Vec<String>>) -> Vec<DiscordAttachmentIn> {
        let Some(blobs) = &self.options.blobs else { return msg.attachments.clone() };
        let mut out = Vec::with_capacity(msg.attachments.len());
        for attachment in &msg.attachments {
            let rehosted = async {
                let (data, mime) = blobs.download(&attachment.url, MAX_BLOB_BYTES).await?;
                // A served `application/octet-stream` tells us nothing, and it
                // decides whether the far side renders the image or a download
                // card. The CDN filename is the better witness in that case.
                let kind = if mime == "application/octet-stream" { mime_from_url(&attachment.url).map(str::to_owned).unwrap_or(mime) } else { mime };
                let ox = media::sha256_hex(&data);
                let (ciphertext, key) = media::encrypt(&data);
                let uploaded = blobs.upload(&ciphertext, &kind, author).await?;
                // Content-addressed URLs arrive extension-less unless the server
                // chose one; BUD-01 serves the same blob either way, and the
                // extension is what Discord's unfurl and Armada's sniffing read.
                // `x` and `size` describe the stored ciphertext, `m` and `ox`
                // the plaintext, as Armada writes them.
                anyhow::Ok(Imeta {
                    url: with_extension(&uploaded.url, &kind),
                    mime: Some(kind),
                    name: attachment.filename.clone(),
                    spoiler: attachment.covered,
                    x: Some(uploaded.sha256),
                    ox: Some(ox),
                    size: Some(ciphertext.len() as u64),
                    encryption: Some(key),
                    ..Default::default()
                })
            };
            match rehosted.await {
                Ok(file) => {
                    tags.push(file.to_tag());
                    // Its tag covers some kinds, and any other only the text.
                    let covered = attachment.covered && !file.covers_itself();
                    out.push(DiscordAttachmentIn { url: file.url, covered, ..attachment.clone() });
                }
                Err(error) => {
                    tracing::warn!(url = %attachment.url, error = %format!("{error:#}"), "blossom rehost failed");
                    out.push(attachment.clone());
                }
            }
        }
        out
    }

    /// A message's files, downloaded to post with it, plus the URLs they were
    /// at (so those can leave the text).
    ///
    /// Every attachment sent from a Concord community is client-encrypted: what
    /// is at its URL is ciphertext, whose `imeta` has the key, and its type too,
    /// which nothing else knows and Discord takes from the file's name.
    async fn fetch_files(&self, files: &[Imeta]) -> (Vec<FileUpload>, Vec<String>) {
        let mut fetched = Vec::new();
        let mut urls = Vec::new();
        let Some(blobs) = &self.options.blobs else { return (fetched, urls) };
        // ATTEMPTS, not successes: a download that 404s or never answers leaves
        // a success count untouched, so a rumor of a few thousand dead imeta
        // tags would still make a few thousand sequential outbound requests.
        let mut attempted = 0;
        // Bytes actually held. MAX_BLOB_BYTES bounds ONE file; every download
        // is retained until the whole rumor is sent, so this is the bound that
        // keeps the process alive.
        let mut held = 0usize;
        'files: for file in files {
            // Advisory only: `size` is whatever the sender wrote, and absent on
            // a tag built to evade this. The byte counter in safe_fetch is the
            // real bound; this just avoids a download that admits it is too big.
            let cap = MAX_BLOB_BYTES.min(MAX_IMETA_TOTAL_BYTES.saturating_sub(held));
            if cap == 0 {
                break;
            }
            if file.size.unwrap_or(0) > cap as u64 {
                continue;
            }
            if !file.can_open() {
                tracing::warn!(url = %file.url, "imeta uses encryption we cannot apply");
                continue;
            }
            for url in file.sources().take(MAX_IMETA_SOURCES) {
                if attempted >= MAX_IMETA_DOWNLOADS {
                    break 'files;
                }
                attempted += 1;
                let opened = async {
                    let (blob, served) = blobs.download(url, cap).await?;
                    let data = file.open(blob).ok_or_else(|| anyhow::anyhow!("it doesn't open, or isn't what its sender uploaded"))?;
                    anyhow::Ok((data, served))
                };
                match opened.await {
                    Ok((data, served)) => {
                        // `m` wins over the served type: on an encrypted attachment
                        // the response describes the CIPHERTEXT.
                        let mime = file.mime.clone().filter(|m| !m.is_empty()).or_else(|| mime_from_url(url).map(str::to_owned)).unwrap_or(served);
                        held += data.len();
                        fetched.push(FileUpload { name: attachment_filename(file, &mime), data });
                        urls.push(file.url.clone());
                        break;
                    }
                    Err(error) => tracing::warn!(%url, error = %format!("{error:#}"), "imeta download failed"),
                }
            }
        }
        (fetched, urls)
    }
}

#[cfg(test)]
#[path = "router_tests.rs"]
mod tests;
