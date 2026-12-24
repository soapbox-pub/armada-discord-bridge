//! Headless Concord client: everything the bridge needs to be a community
//! member. Join from an invite, fold the Control Plane, and publish chat rumors
//! signed by any local identity (primary or puppet).
//!
//! Loop prevention layer 1 lives here: every rumor the bridge publishes carries
//! a `proxy` tag naming its Discord origin, and the router refuses to bridge any
//! incoming rumor that has one.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{Context, bail};
use concord::chat::Binding;
use concord::community::{ChannelView, Membership};
use concord::control::{FoldedControl, fold_control, seal_edition};
use concord::grant::GrantBlocked;
use concord::edition::{Edition, parse_edition};
use concord::guestbook::{
    Coalesced, FoldedTimeout, GuestbookHistory, GuestbookOpts, MemberState, OwnNickname, Picture, TimeoutBook, WantedPicture, coalesce, fold_identities, fold_timeouts,
    guestbook_history,
};
use concord::invite::{InviteBundle, parse_invite_link, resolve_bundle};
use concord::judge::{Post, Verdict, judge_post};
use concord::kinds::{self, Plane};
use concord::roles::{Role, perm};
use concord::rumor::Rumor;
use concord::stream::{
    MAX_EVENT_BYTES, Opened, StreamKey, WrapOptions, check_channel_binding, check_writer_binding, open_plane_wrap, seal_and_wrap, seal_rumor, wrap_seal,
};
use concord::delivery::ParsedDelivery;
use concord::writers::{current_writer, ledger_locked, rides_writer_address, writer_bit};
use nostr::prelude::*;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::task::JoinHandle;

use crate::recent::RecentIds;
use crate::relays::RelayLike;
use crate::writer_keys::{HeldWriters, UsableWriter, fetch_writer_deliveries, take_writer_deliveries, usable_writer, writer_needs};

/// NIP-48 tag stamped on every bridge-published rumor:
/// `["proxy", <discord permalink>, "web"]`. The full URL keeps the origin
/// clickable in any client that surfaces proxy tags.
pub const TAG_PROXY: &str = "proxy";

/// How long `subscribe_control` gathers arriving control wraps before re-folding.
pub const CONTROL_REFOLD: Duration = Duration::from_millis(250);

pub fn proxy_tag(guild_id: &str, channel_id: &str, message_id: &str) -> Vec<String> {
    vec![TAG_PROXY.into(), format!("https://discord.com/channels/{guild_id}/{channel_id}/{message_id}"), "web".into()]
}

/// True when a rumor was published by any bridge (ours or a peer's).
pub fn has_proxy_tag(tags: &[Vec<String>]) -> bool {
    tags.iter().any(|t| t.first().is_some_and(|n| n == TAG_PROXY))
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// A chat rumor opened and binding-checked against the channel that read it.
#[derive(Clone, Debug)]
pub struct OpenedChat {
    pub rumor: Rumor,
    /// The ordering time in ms.
    pub ms: u64,
    pub channel_id_hex: String,
    pub epoch: u64,
    /// The writer epoch whose address served it, in a restricted Channel.
    pub writer_epoch: Option<u64>,
}

/// Why the bridge declined to post for someone: Armada's readers would hold or
/// collapse the post, so publishing it would only put a message on the relays
/// that nobody sees, while Discord shows it as delivered.
#[derive(Debug, thiserror::Error)]
#[error("{reason}")]
pub struct PostRefused {
    pub reason: &'static str,
    /// Every Discord member's post would be refused here, not one member's.
    pub channel_wide: bool,
    /// This member could post once an Armada moderator lets them: they lack a
    /// Role that posts here (approval to post), or hold one and their writer
    /// key hasn't been delivered yet.
    pub awaiting: bool,
}

impl PostRefused {
    fn channel(reason: &'static str) -> PostRefused {
        PostRefused { reason, channel_wide: true, awaiting: false }
    }

    fn awaiting(reason: &'static str) -> PostRefused {
        PostRefused { reason, channel_wide: false, awaiting: true }
    }
}

/// Powers over other members or the Community: a Role holding any is staff's,
/// not the way a member is let in to post (Armada `isPlainRole`).
const MANAGEMENT_BITS: u64 = perm::STAFF
    | perm::KICK
    | perm::MANAGE_MESSAGES
    | perm::MUTE_MEMBERS
    | perm::DEAFEN_MEMBERS
    | perm::MOVE_MEMBERS
    | perm::MODERATE_MEMBERS
    | perm::MANAGE_NICKNAMES;

/// How long a Channel's writer deliveries, as read, answer for an identity
/// still owed a key before they are read again.
const WRITER_REREAD: Duration = Duration::from_secs(30);

/// Writer keys by identity, and each restricted Channel's writer deliveries as
/// last read, for any of this client's identities to take from (CORD-03 §1).
#[derive(Default)]
struct WriterBook {
    held: HashMap<String, HeldWriters>,
    deliveries: HashMap<String, ReadDeliveries>,
}

struct ReadDeliveries {
    /// The live writer epoch they were read for: a new one is read afresh.
    epoch: u64,
    at: std::time::Instant,
    list: Vec<ParsedDelivery>,
}

/// Every address a Channel's posts arrive at: its read streams and, in a
/// restricted Channel, its writer addresses.
pub fn channel_addresses(channel: &ChannelView) -> Vec<PublicKey> {
    channel.streams.iter().map(|s| s.key.pubkey()).chain(channel.writers.iter().map(|w| w.pk)).collect()
}

impl OpenedChat {
    pub fn rumor_id(&self) -> &str {
        &self.rumor.id
    }
    pub fn author(&self) -> &str {
        &self.rumor.pubkey
    }
    pub fn kind(&self) -> u16 {
        self.rumor.kind
    }
    pub fn content(&self) -> &str {
        &self.rumor.content
    }
    pub fn tags(&self) -> &[Vec<String>] {
        &self.rumor.tags
    }
}

/// Open one chat wrap for `channel`, or `None` if it is not readable there.
///
/// A retired epoch is sealed history, not a live channel: anything sealed under
/// its key but dated after the superseding rotation is refused, so key
/// possession alone cannot keep an ejected member writing into an epoch the
/// community rotated away from.
pub fn open_chat(wrap: &Event, channel: &ChannelView) -> Option<OpenedChat> {
    if let Some(stream) = channel.streams.iter().find(|s| s.key.pubkey() == wrap.pubkey) {
        let key: StreamKey = (&stream.key).into();
        return finish_chat(wrap, &key, channel, stream.epoch, stream.retired_at, None);
    }
    // A writer address signs its wraps with the writer key but encrypts under
    // the Channel's READ key (CORD-03 §1), so it is tried under every one.
    let writer = channel.writers.iter().find(|w| w.pk == wrap.pubkey)?;
    channel.streams.iter().find_map(|stream| {
        let key = StreamKey { pk: writer.pk, conv_key: stream.key.conv_key, sk: None, restricted: false };
        finish_chat(wrap, &key, channel, stream.epoch, stream.retired_at, Some(writer.epoch))
    })
}

fn finish_chat(wrap: &Event, key: &StreamKey, channel: &ChannelView, epoch: u64, retired_at: Option<u64>, writer_epoch: Option<u64>) -> Option<OpenedChat> {
    // Plane::Chat also refuses a plaintext seal: that would make the message a
    // standalone signed artifact any relay could display (CORD-02 §5).
    let opened = open_plane_wrap(wrap, key, Plane::Chat).ok()?;
    check_channel_binding(&opened.rumor, &channel.id_hex, epoch).ok()?;
    check_writer_binding(&opened.rumor, writer_epoch).ok()?;
    if retired_at.is_some_and(|cutoff| opened.rumor.created_at > cutoff) {
        return None;
    }
    Some(OpenedChat { ms: opened.ms, rumor: opened.rumor, channel_id_hex: channel.id_hex.clone(), epoch, writer_epoch })
}

/// What resolving an invite yields.
pub struct JoinResult {
    pub membership: Membership,
    pub bundle: InviteBundle,
}

/// Resolve an Armada invite URL into join material: fetch the kind-33301 bundle,
/// decrypt it with the fragment token, and validate the self-certifying id.
///
/// Raced across relays rather than merged: one bundle is all this needs, every
/// relay serving it serves the same self-certifying bytes, and validation
/// refuses a forgery — so the first relay to answer is as good as all of them.
/// Merging made every boot wait out the slowest relay for each of ~200 bridges,
/// and made one unresponsive relay look exactly like a deleted bundle.
pub async fn resolve_invite(invite_url: &str, relays: &dyn RelayLike) -> anyhow::Result<JoinResult> {
    let link = parse_invite_link(invite_url).context("not a valid Armada invite URL")?;
    let signer = PublicKey::from_hex(&link.link_signer)?;
    let filter = Filter::new().kind(Kind::Custom(kinds::INVITE_BUNDLE)).author(signer).limit(8);
    let events = relays.query_race(vec![filter]).await;
    // A revocation tombstone among what the relay returned revokes the link (CORD-05 §2).
    let bundle = resolve_bundle(&events, &link, now_ms())?;
    let membership = Membership::from_bundle(&bundle, now_ms());
    Ok(JoinResult { membership, bundle })
}

/// Aborts its task when dropped, taking the task's subscription with it.
pub struct TaskGuard(JoinHandle<()>);

impl TaskGuard {
    pub fn spawn(task: impl std::future::Future<Output = ()> + Send + 'static) -> TaskGuard {
        TaskGuard(tokio::spawn(task))
    }
}

impl Drop for TaskGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub type ChatHandler = Arc<dyn Fn(OpenedChat) + Send + Sync>;
pub type CursorHandler = Arc<dyn Fn(String, u64) + Send + Sync>;
pub type FoldHandler = Arc<dyn Fn(Arc<FoldedControl>) + Send + Sync>;

/// The latest Control Plane fold, shareable between clients of one community.
type FoldCell = Arc<RwLock<Option<Arc<FoldedControl>>>>;

/// The Guestbook as read, shared like the fold: its Timeouts, kept raw since
/// whether one counts is judged against the Roster as it stands (CORD-04 §8),
/// and every other entry, which says who is a member and when one was away
/// (CORD-02 §5), as restricted Channels judge posts by (CORD-03 §1).
#[derive(Default)]
struct GuestbookBook {
    timeouts: TimeoutBook,
    entries: HashMap<EventId, Opened>,
    /// A whole read held it. Until one has, membership isn't judged, as
    /// Armada judges with its Guestbook unread.
    whole: bool,
    /// Moves with every entry taken, for each client's reading of it.
    generation: u64,
}

type GuestbookCell = Arc<RwLock<GuestbookBook>>;

/// The Guestbook as one client reads it against one fold: each member's
/// entries in order, and their final state.
pub struct GuestbookView {
    pub history: GuestbookHistory,
    pub members: HashMap<String, Coalesced>,
    /// The Nicknames members go by here (CORD-04 §10), from the live epoch.
    pub nicknames: HashMap<String, String>,
    /// The pictures riding them.
    pub pictures: HashMap<String, Picture>,
}

/// The Guestbook's last readings, shared by every client of one community
/// (`sharing_fold`) as the entries they read are: a reading depends on the
/// shared fold, the entries' generation and the roots it is read by, never on
/// the client, so a community's bridges hold one between them, not one each.
type GuestbookCache = std::sync::Mutex<Vec<GuestbookReading>>;

struct GuestbookReading {
    fold: Arc<FoldedControl>,
    generation: u64,
    roots: [u8; 32],
    view: Arc<GuestbookView>,
}

/// Readings kept at once: one per set of roots a community's clients hold, as a
/// bridge a Refounding left out holds others; almost always one.
const GUESTBOOK_READINGS: usize = 4;

/// What a reading depends on besides the fold and the entries: the roots it is
/// read by, which name the live epoch's Guestbook and each held epoch's minter
/// (CORD-02 §5). A digest, so the cache holds no copy of a root.
fn guestbook_roots(community: &Membership) -> [u8; 32] {
    let mut digest = Sha256::new();
    digest.update(format!("{}:{}", community.root_epoch, community.root));
    for r in &community.held_roots {
        digest.update(format!("|{}:{}:{}", r.epoch, r.key, r.refounder.as_deref().unwrap_or("")));
    }
    digest.finalize().into()
}

/// Told of each Kick the live Guestbook takes.
pub type KickHandler = Arc<dyn Fn(&Opened) + Send + Sync>;

/// How long a key watcher lets a rotation's chunks land before reading it.
const KEY_SETTLE: Duration = Duration::from_millis(750);

/// A shared fold and this client's keyed reading of it (see `folded`).
type KeyedCache = std::sync::Mutex<Option<(Arc<FoldedControl>, Arc<FoldedControl>)>>;

/// One entry of the kind-10304 command manifest (Armada's draft bot NIP).
pub struct BotCommand {
    pub name: &'static str,
    pub description: &'static str,
    pub args: Vec<BotCommandArg>,
}

pub struct BotCommandArg {
    pub name: &'static str,
    pub kind: &'static str,
    pub description: &'static str,
    pub required: bool,
    pub choices: Option<Vec<&'static str>>,
}

pub struct ConcordClient {
    /// Swapped when a rotation or delivery hands this client a channel key
    /// while it runs (see `follow_channel_keys`).
    community: RwLock<Arc<Membership>>,
    relays: Arc<dyn RelayLike>,
    primary: Keys,
    folded: FoldCell,
    keyed: KeyedCache,
    guestbook: GuestbookCell,
    guestbook_view: Arc<GuestbookCache>,
    on_kick: RwLock<Option<KickHandler>>,
    /// Every identity's writer keys for restricted Channels (CORD-03 §1).
    writers: RwLock<WriterBook>,
    /// Held while the access plane is read, so a burst reads it once.
    writer_read: tokio::sync::Mutex<()>,
    /// The control editions found so far, for every client of the community.
    synced: Arc<RwLock<Synced>>,
    /// See [`ConcordClient::cut_short`].
    cut_short: Arc<tokio::sync::Notify>,
}

/// Control editions by wrap id, the addresses they were read at, and the newest root of
/// whoever read them.
#[derive(Default)]
struct Synced {
    root: Option<(u64, Reverse<String>)>,
    streams: Vec<PublicKey>,
    editions: HashMap<EventId, Edition>,
}

/// Where a community's root comes among all it had: a later epoch after, and of two at one
/// epoch the lower (CORD-06 §3).
fn root_order(held: &Membership) -> (u64, Reverse<String>) {
    (held.root_epoch, Reverse(held.root.to_lowercase()))
}

impl ConcordClient {
    pub fn new(community: Membership, relays: Arc<dyn RelayLike>, primary: Keys) -> Arc<ConcordClient> {
        // NIP-42-gated relays require AUTH as every queried stream author.
        let mut keys = stream_keys(&community.control_streams());
        keys.extend(stream_keys(&community.guestbook_streams()));
        relays.register_auth_keys(keys);
        Arc::new(ConcordClient {
            community: RwLock::new(Arc::new(community)),
            relays,
            primary,
            folded: FoldCell::default(),
            keyed: KeyedCache::default(),
            guestbook: GuestbookCell::default(),
            guestbook_view: Arc::default(),
            on_kick: RwLock::default(),
            writers: RwLock::default(),
            writer_read: tokio::sync::Mutex::default(),
            synced: Arc::default(),
            cut_short: Arc::default(),
        })
    }

    /// A client for another member of `with`'s community: its own membership
    /// (so its own private-channel keys) and posting identity, over `with`'s
    /// relays and reading `with`'s fold. The fold depends only on the base the
    /// two must share: a Direct Invite can add channel keys but never move it.
    pub fn sharing_fold(community: Membership, primary: Keys, with: &ConcordClient) -> Arc<ConcordClient> {
        debug_assert_eq!(community.community_id, with.community().community_id);
        Arc::new(ConcordClient {
            community: RwLock::new(Arc::new(community)),
            relays: with.relays.clone(),
            primary,
            folded: with.folded.clone(),
            keyed: KeyedCache::default(),
            guestbook: with.guestbook.clone(),
            guestbook_view: with.guestbook_view.clone(),
            on_kick: RwLock::default(),
            writers: RwLock::default(),
            writer_read: tokio::sync::Mutex::default(),
            synced: with.synced.clone(),
            cut_short: with.cut_short.clone(),
        })
    }

    pub fn community(&self) -> Arc<Membership> {
        self.community.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Take a membership holding newer channel keys. The base may not move:
    /// the fold this client shares was read from it.
    pub fn set_community(&self, community: Membership) {
        debug_assert_eq!(community.community_id, self.community().community_id);
        *self.community.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(community);
        // The creators a keyed fold opened depend on the keys held. The Guestbook's
        // reading depends on the roots, which its readings are keyed by.
        *self.keyed.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// The writer keys the primary holds.
    pub fn held_writers(&self) -> HeldWriters {
        self.held_writers_of(&self.primary_pk())
    }

    /// The writer keys an identity holds.
    pub fn held_writers_of(&self, pk: &str) -> HeldWriters {
        self.writers.read().unwrap_or_else(|e| e.into_inner()).held.get(pk).cloned().unwrap_or_default()
    }

    /// Hold these writer epochs for the primary too, replacing any held under the same id.
    pub fn adopt_writers(&self, writers: HeldWriters) {
        let pk = self.primary_pk();
        self.writers.write().unwrap_or_else(|e| e.into_inner()).held.entry(pk).or_default().extend(writers);
    }

    /// The live writer key `author` may make a write of `kind` with in this
    /// Channel: one it holds, or one the deliveries already read hand it.
    /// A puppet is a member like any other here, owed a key once an Armada
    /// moderator lets it post.
    pub fn writer_for(&self, channel_id_hex: &str, author: &Keys, kind: u16) -> Option<UsableWriter> {
        let f = self.folded()?;
        let cid = self.community().id();
        let me = author.public_key().to_hex();
        let held = self.held_writers_of(&me);
        let guestbook = self.guestbook_view();
        let history = guestbook.as_deref().map(|g| &g.history);
        if let Some(w) = usable_writer(&f, &cid, channel_id_hex, &me, kind, &held, history) {
            return Some(w);
        }
        let mut book = self.writers.write().unwrap_or_else(|e| e.into_inner());
        let taken = take_writer_deliveries(&book.deliveries.get(channel_id_hex)?.list, author, &cid, &f, channel_id_hex, &held);
        if taken.is_empty() {
            return None;
        }
        let held = book.held.entry(me.clone()).or_default();
        held.extend(taken);
        usable_writer(&f, &cid, channel_id_hex, &me, kind, held, history)
    }

    /// Read a restricted Channel's writer deliveries again if `author` is
    /// owed a key the last read didn't hand it: none was read for the live
    /// epoch, or not for a while. Only from the live window's start, so a
    /// Channel's long history of approvals is read once per epoch at most.
    async fn read_writer_deliveries(&self, channel_id_hex: &str, author: &Keys) {
        let Some(f) = self.folded() else { return };
        let Some(live) = f.writers.get(channel_id_hex).and_then(current_writer) else { return };
        let me = author.public_key().to_hex();
        let community = self.community();
        let fresh = |book: &WriterBook| book.deliveries.get(channel_id_hex).is_some_and(|d| d.epoch == live.epoch && d.at.elapsed() < WRITER_REREAD);
        if writer_needs(&f, &community.id(), channel_id_hex, &me, &self.held_writers_of(&me)).is_none() {
            return;
        }
        let _reading = self.writer_read.lock().await;
        if fresh(&self.writers.read().unwrap_or_else(|e| e.into_inner())) {
            return;
        }
        let since = live.from.saturating_sub(concord::judge::ENTRY_SKEW_MS) / 1000;
        let list = match fetch_writer_deliveries(self.relays.as_ref(), &community, &f, channel_id_hex, since).await {
            Ok(list) => list,
            Err(error) => {
                tracing::warn!(channel = %&channel_id_hex[..8.min(channel_id_hex.len())], error = %format!("{error:#}"), "reading writer deliveries failed");
                Vec::new()
            }
        };
        let read = ReadDeliveries { epoch: live.epoch, at: std::time::Instant::now(), list };
        self.writers.write().unwrap_or_else(|e| e.into_inner()).deliveries.insert(channel_id_hex.to_owned(), read);
    }

    /// Where a write of `kind` by `author` goes: the read address, or in a
    /// restricted Channel the live writer address (signed by the writer key,
    /// encrypted under the read key) and the tags committing its epoch and
    /// certificate (Armada `sendTarget`). In a Locked one reactions and
    /// deletions go there too.
    fn send_target(&self, channel: &ChannelView, author: &Keys, kind: u16) -> (StreamKey, Vec<Vec<String>>) {
        let read: StreamKey = (&channel.current().key).into();
        let rides = self.folded().is_some_and(|f| f.restricting_ledger(&channel.id_hex).is_some_and(|l| rides_writer_address(kind, ledger_locked(l))));
        match rides.then(|| self.writer_for(&channel.id_hex, author, kind)).flatten() {
            Some(w) => (w.stream(&read), w.tags()),
            None => (read, vec![]),
        }
    }

    pub fn relays(&self) -> &Arc<dyn RelayLike> {
        &self.relays
    }

    /// The bridge's own posting identity; the router skips its messages.
    pub fn primary(&self) -> &Keys {
        &self.primary
    }

    pub fn primary_pk(&self) -> String {
        self.primary.public_key().to_hex()
    }

    /// The community's fold as THIS client reads it. The shared fold is keyless
    /// (bridges of one community never pool keys), but a sealed Private
    /// Channel's creator is readable only with its key and changes who may view
    /// it (CORD-04 §8), so each client adds the creators its own keys open, as
    /// Armada's fold does. Cached per shared fold: opening seals on every
    /// judged post would be the hot path.
    pub fn folded(&self) -> Option<Arc<FoldedControl>> {
        let base = self.folded.read().unwrap_or_else(|e| e.into_inner()).clone()?;
        if !base.ranked {
            return Some(base);
        }
        let mut cache = self.keyed.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((from, keyed)) = cache.as_ref()
            && Arc::ptr_eq(from, &base)
        {
            return Some(keyed.clone());
        }
        let creators = self.community().open_creators(&base);
        let keyed = if creators.is_empty() {
            base.clone()
        } else {
            let mut f = (*base).clone();
            f.roster.creators = creators;
            Arc::new(f)
        };
        *cache = Some((base, keyed.clone()));
        Some(keyed)
    }

    /// Install a fold directly (tests, and folds computed elsewhere).
    pub fn set_folded(&self, folded: FoldedControl) {
        *self.folded.write().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(folded));
    }

    fn fold(&self, editions: &[Edition]) -> Arc<FoldedControl> {
        let folded = Arc::new(fold_control(editions, &self.community().id(), &self.community().owner, None, None));
        *self.folded.write().unwrap_or_else(|e| e.into_inner()) = Some(folded.clone());
        folded
    }

    fn control_filter(&self) -> Filter {
        let pks = self.community().control_streams().iter().map(|s| s.pk).collect::<Vec<_>>();
        Filter::new().kind(Kind::Custom(kinds::WRAP)).authors(pks)
    }

    /// Open control wraps into editions, skipping anything that is not one.
    fn open_editions(&self, wraps: &[Event]) -> Vec<Edition> {
        let streams = self.community().control_streams();
        wraps
            .iter()
            .filter_map(|w| {
                let stream = streams.iter().find(|s| s.pk == w.pubkey)?;
                parse_edition(open_plane_wrap(w, stream, Plane::Control).ok()?).ok()
            })
            .collect()
    }

    /// Fetch and fold the Control Plane (channels, roles, banlist).
    ///
    /// Settled, not merged across every relay: a start waited out the slowest
    /// relay of its community on this fold, and a boot took ~40 minutes while
    /// one sat at 7.7s (2026-10-16). What a late relay holds — a channel, a
    /// role, a ban — reaches the fold through the live control subscription,
    /// which replays the whole plane from every relay and re-folds within
    /// CONTROL_REFOLD of it arriving. A start that misses a channel this way
    /// re-folds once, then retries on backoff.
    ///
    /// The Guestbook rides the same read, whole: catch-up backfill runs on
    /// this first fold, before the live subscription has delivered anything,
    /// so without its Timeouts a timed-out member's posts from while the
    /// bridge was down were mirrored, and a departure is judged from any time
    /// since the member's first window (CORD-03 §1).
    pub async fn sync_control(&self) -> anyhow::Result<Arc<FoldedControl>> {
        let community = self.community();
        let (root, streams) = (Some(root_order(&community)), community.control_streams().iter().map(|s| s.pk).collect::<Vec<_>>());
        let (guestbook, guestbook_filter) = self.guestbook_filter();
        // Paged, and each filter on its own: a Community past a relay's REQ
        // cap (a few hundred approval Grants will do it) otherwise folds from
        // its newest editions alone, and every Channel and Role defined
        // before them vanishes.
        let (control, entries) = tokio::try_join!(self.relays.query_all(self.control_filter()), self.relays.query_all(guestbook_filter))?;
        let folded = {
            let mut synced = self.synced.write().unwrap_or_else(|e| e.into_inner());
            match self.folded() {
                // A newer root was taken and read meanwhile, or this client is yet to take it.
                Some(newer) if synced.root > root => newer,
                _ => {
                    // What was found of the same planes before is as true as ever, and this
                    // read may have been cut short.
                    if synced.streams != streams {
                        *synced = Synced { root, streams, editions: HashMap::new() };
                    }
                    synced.editions.extend(control.events.iter().filter_map(|w| Some((w.id, self.open_editions(std::slice::from_ref(w)).pop()?))));
                    self.fold(&synced.editions.values().cloned().collect::<Vec<_>>())
                }
            }
        };
        for wrap in &entries.events {
            self.take_guestbook(wrap, &guestbook);
        }
        {
            let mut book = self.guestbook.write().unwrap_or_else(|e| e.into_inner());
            book.whole = true;
            book.generation += 1;
        }
        if !control.whole || !entries.whole {
            let community = &community.community_id[..8];
            tracing::warn!(community, control = control.whole, guestbook = entries.whole, "no relay could be read to its end");
            self.cut_short.notify_one();
        }
        Ok(folded)
    }

    /// Notified when a [`ConcordClient::sync_control`] may have missed something, by any
    /// client of the community.
    pub fn cut_short(&self) -> &Arc<tokio::sync::Notify> {
        &self.cut_short
    }

    /// Whether the root this client reads from is the Community's own, by
    /// what the last whole read found (CORD-05 §1): see
    /// [`concord::community::authenticate_root`].
    pub fn root_verdict(&self) -> concord::community::RootVerdict {
        let editions: Vec<Edition> = self.synced.read().unwrap_or_else(|e| e.into_inner()).editions.values().cloned().collect();
        concord::community::authenticate_root(&self.community(), &editions)
    }

    /// Channels readable with held keys, per the current fold.
    pub fn channels(&self) -> Vec<ChannelView> {
        let channels = self.community().channels(self.folded().as_deref());
        let keys = channels.iter().flat_map(|c| c.streams.iter().map(|s| s.key.keys.clone())).collect();
        self.relays.register_auth_keys(keys);
        channels
    }

    pub fn channel(&self, id_hex: &str) -> Option<ChannelView> {
        self.channels().into_iter().find(|c| c.id_hex == id_hex)
    }

    /// Honest clients drop banned authors; the bridge must never publish for them.
    pub fn is_banned(&self, pubkey_hex: &str) -> bool {
        self.folded().is_some_and(|f| f.banned.contains(pubkey_hex))
    }

    pub fn is_authorized(&self, pubkey_hex: &str, bits: u64) -> bool {
        self.folded().is_some_and(|f| f.roster.is_authorized(pubkey_hex, &self.community().owner, bits))
    }

    /// MANAGE_MESSAGES holder (or owner) per the current fold.
    pub fn is_moderator(&self, pubkey_hex: &str) -> bool {
        self.is_authorized(pubkey_hex, perm::MANAGE_MESSAGES)
    }

    /// May `deleter`'s kind 5 hide `author`'s message in this Channel (CORD-03 §3)?
    /// Against the CURRENT Roster: Manage Messages in the Channel (its
    /// overwrites on the ranked Roster) and a strict outrank of the author; the
    /// citation is a sync floor, so an uncited moderator hide waits rather than
    /// counting on a Grant this fold hasn't read.
    pub fn may_hide(&self, deleter: &str, author: &str, channel_id_hex: &str, cited: Option<&concord::edition::Citation>) -> bool {
        let Some(f) = self.folded() else { return false };
        f.may_hide_in(deleter, author, channel_id_hex) && f.citation_satisfied(&self.community().id(), deleter, cited)
    }

    /// The Timeouts running now, judged against the current Roster.
    pub fn timeouts(&self) -> HashMap<String, FoldedTimeout> {
        let Some(f) = self.folded() else { return HashMap::new() };
        let opened: Vec<Opened> = {
            let mut book = self.guestbook.write().unwrap_or_else(|e| e.into_inner());
            book.timeouts.prune(|a| f.moderates_members(a));
            book.timeouts.rumors()
        };
        let cid = self.community().id();
        fold_timeouts(&opened, now_ms(), &f.owner, &f.banned, |actor, target, citation| {
            f.roster.can_act_on_member(actor, &f.owner, target, perm::MODERATE_MEMBERS) && f.citation_satisfied(&cid, actor, citation)
        })
    }

    /// How Armada's readers judge this post (CORD-03 §1, CORD-04 §8). Without a
    /// fold nothing can be judged, and the bridge never runs without one.
    pub fn judge(&self, chat: &OpenedChat) -> Verdict {
        let Some(f) = self.folded() else { return Verdict::Stands };
        let post = Post { author: chat.author(), kind: chat.kind(), ms: chat.ms, edited_ms: None, tags: chat.tags() };
        let public_until = self.community().public_until(&f, &chat.channel_id_hex);
        let guestbook = self.guestbook_view();
        judge_post(&f, &self.community().id(), &chat.channel_id_hex, post, &self.timeouts(), guestbook.as_deref().map(|g| &g.history), now_ms(), public_until)
    }

    /// The Guestbook read against the fold as this client reads it (CORD-02
    /// §5): each member's entries and final state, a Kick or a departure
    /// judged as the Roster stands. `None` until a whole read held it. Cached
    /// per fold and per entry taken: every judged post reads it.
    pub fn guestbook_view(&self) -> Option<Arc<GuestbookView>> {
        // The shared fold, not this client's keyed reading of it: no Channel's
        // creator bears on the Guestbook, so the community's clients share a reading.
        let f = self.folded.read().unwrap_or_else(|e| e.into_inner()).clone()?;
        let generation = {
            let book = self.guestbook.read().unwrap_or_else(|e| e.into_inner());
            if !book.whole {
                return None;
            }
            book.generation
        };
        let roots = guestbook_roots(&self.community());
        // Held while reading: another client of the community wanting the same
        // reading waits for this one rather than making its own.
        let mut cache = self.guestbook_view.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(reading) = cache.iter().find(|r| Arc::ptr_eq(&r.fold, &f) && r.generation == generation && r.roots == roots) {
            return Some(reading.view.clone());
        }
        let timeouts = self.timeouts();
        let cid = self.community().id();
        let view = self.read_guestbook(&f, |opened, opts| {
            let here: Vec<Opened> = opened.iter().filter(|e| opts.live_pk.as_ref() == Some(&e.stream_pk)).cloned().collect();
            let shown = fold_identities(&here, now_ms(), &f.banned, &timeouts, |actor, target, citation| {
                concord::guestbook::may_name(&f, actor, target) && (actor == target || f.citation_satisfied(&cid, actor, citation))
            });
            GuestbookView { history: guestbook_history(opened, opts), members: coalesce(opened, opts), nicknames: shown.nicknames, pictures: shown.pictures }
        });
        let view = Arc::new(view);
        // A reading of an older fold or generation is spent.
        cache.retain(|r| Arc::ptr_eq(&r.fold, &f) && r.generation == generation);
        if cache.len() >= GUESTBOOK_READINGS {
            cache.remove(0);
        }
        cache.push(GuestbookReading { fold: f, generation, roots, view: view.clone() });
        Some(view)
    }

    /// `read` over every Guestbook entry held, with how this Community's
    /// Guestbook is read against `f`.
    fn read_guestbook<R>(&self, f: &FoldedControl, read: impl FnOnce(&[Opened], &GuestbookOpts) -> R) -> R {
        let opened: Vec<Opened> = self.guestbook.read().unwrap_or_else(|e| e.into_inner()).entries.values().cloned().collect();
        let community = self.community();
        let cid = community.id();
        let can_kick = |actor: &str, target: &str, citation: Option<&concord::edition::Citation>, _ms: u64| f.may_kick(actor, target) && f.citation_satisfied(&cid, actor, citation);
        let may_rotate = |pk: &str| pk == f.owner || (!f.banned.contains(pk) && f.roster.has(pk, perm::BAN));
        let (snapshot_authority_of, unrecorded) = community.guestbook_authorities();
        let opts = GuestbookOpts {
            now_ms: now_ms(),
            banned: &f.banned,
            can_kick: &can_kick,
            snapshot_authority_of,
            unrecorded,
            may_rotate: &may_rotate,
            live_pk: Some(community.current_guestbook_stream().pk_hex()),
        };
        read(&opened, &opts)
    }

    /// `pk`'s standing in the Guestbook read whole: `None` while it's unread,
    /// or when it holds nothing of theirs.
    pub fn member_state(&self, pk: &str) -> Option<MemberState> {
        self.guestbook_view()?.members.get(pk).map(|m| m.state)
    }

    /// What posts are judged by, as a mark that moves whenever it does: the
    /// fold this client reads, and the Guestbook's entries.
    pub fn reading_mark(&self) -> (usize, u64) {
        let fold = self.folded().map_or(0, |f| Arc::as_ptr(&f) as usize);
        (fold, self.guestbook.read().unwrap_or_else(|e| e.into_inner()).generation)
    }

    /// The Nickname `pk` goes by in this community (CORD-04 §10), if any.
    pub fn nickname(&self, pk: &str) -> Option<String> {
        self.guestbook_view()?.nicknames.get(pk).cloned()
    }

    /// What `pk`'s own Nickname needs to show `nick` and `picture` (CORD-04
    /// §10), judged against the Guestbook read whole: `None` until it is.
    pub fn own_nickname(&self, pk: &str, nick: &str, picture: WantedPicture) -> Option<OwnNickname> {
        let f = self.folded()?;
        let opened: Vec<Opened> = {
            let book = self.guestbook.read().unwrap_or_else(|e| e.into_inner());
            if !book.whole {
                return None;
            }
            book.entries.values().cloned().collect()
        };
        let community = self.community();
        let (cid, live) = (community.id(), community.current_guestbook_stream().pk_hex());
        Some(concord::guestbook::own_nickname(&opened, &live, pk, nick, picture, now_ms(), &f.banned, &self.timeouts(), |actor, target, citation| {
            concord::guestbook::may_name(&f, actor, target) && (actor == target || f.citation_satisfied(&cid, actor, citation))
        }))
    }

    /// Publish `author`'s Guestbook Join (the primary's by default), dated
    /// `ms`, unless a state of theirs stands in the Guestbook read whole: never
    /// over a Join, and never over a moderator's Kick, which stands until
    /// they're let back in. One a Refounding's snapshot left out is restored
    /// at its cut, so two instances write one rumor (CORD-02 §5). Unread, it
    /// joins. Returns whether it published.
    pub async fn ensure_joined(&self, ms: u64, author: Option<&Keys>) -> anyhow::Result<bool> {
        let author = author.unwrap_or(&self.primary);
        let pk = author.public_key().to_hex();
        let state = self.member_state(&pk);
        if matches!(state, Some(MemberState::Join | MemberState::Kick)) {
            return Ok(false);
        }
        let ms = match (state, self.folded()) {
            (Some(MemberState::Refounded), Some(f)) => {
                self.read_guestbook(&f, |opened, opts| concord::guestbook::join_to_restore(opened, opts, &pk, &f.owner)).unwrap_or(ms)
            }
            _ => ms,
        };
        self.rejoin(ms, Some(author)).await?;
        Ok(true)
    }

    /// Publish `author`'s Join whatever stands, and hold it as read: how a
    /// member a moderator kicked comes back, when someone lets them.
    pub async fn rejoin(&self, ms: u64, author: Option<&Keys>) -> anyhow::Result<()> {
        let wrap = self.publish_join(ms, author).await?;
        self.take_guestbook(&wrap, &self.community().guestbook_streams());
        Ok(())
    }

    /// Publish `author`'s Leave, unless they're no member already: one kicked,
    /// gone or left out by a Refounding has nothing to leave. Returns whether
    /// it published.
    pub async fn leave(&self, ms: u64, author: &Keys) -> anyhow::Result<bool> {
        let pk = author.public_key().to_hex();
        if matches!(self.member_state(&pk), Some(MemberState::Kick | MemberState::Leave | MemberState::Refounded)) {
            return Ok(false);
        }
        self.publish_guestbook(&concord::guestbook::leave(&pk, ms), author).await?;
        Ok(true)
    }

    /// Who to tell of each Kick the live Guestbook takes.
    pub fn set_on_kick(&self, handler: KickHandler) {
        *self.on_kick.write().unwrap_or_else(|e| e.into_inner()) = Some(handler);
    }

    /// Why a write of `kind` by `author` would not stand in this Channel, if it
    /// wouldn't: in a restricted Channel without a writer key it would be held
    /// from every reader, and with Send Messages denied it would be collapsed.
    /// Reactions and deletions stay at the read address, judged by no ledger,
    /// except in a Locked Channel. Answers from the writer deliveries already
    /// read; [`ConcordClient::refusal`] reads them again when that's worth it.
    pub fn post_refusal(&self, channel: &ChannelView, author: &Keys, kind: u16) -> Option<PostRefused> {
        let f = self.folded()?;
        let pk = author.public_key().to_hex();
        if f.banned.contains(&pk) {
            return Some(PostRefused { reason: "this member is banned from the Armada community", channel_wide: false, awaiting: false });
        }
        // A Kick stands until they're let back in: their puppet isn't joined
        // again, and what it would post isn't sent.
        if self.member_state(&pk) == Some(MemberState::Kick) {
            return Some(PostRefused { reason: "an Armada moderator removed this member from the community", channel_wide: false, awaiting: false });
        }
        let ledger = f.restricting_ledger(&channel.id_hex);
        // A writer posts at the writer address; the owner and a manager's posts
        // stand at the read address too (CORD-03 §1). Reactions and deletions
        // ride it only in a Locked Channel.
        if rides_writer_address(kind, ledger.is_some_and(ledger_locked))
            && ledger.is_some()
            && !f.manages_channels(&pk)
            && self.writer_for(&channel.id_hex, author, kind).is_none()
        {
            return Some(self.unwritable(&f, &channel.id_hex, &pk, kind, true, "the Armada channel is read-only: only its writers can post there"));
        }
        // A Timeout is a moderator's word on Armada: posts, edits and reactions
        // inside it collapse there (CORD-04 §8), so a timed-out puppet's aren't
        // sent. Deleting their own messages is still theirs to do. This and the
        // checks below ran only for kinds riding the writer address, so outside
        // a Locked Channel every reaction skipped them.
        if kind != kinds::DELETE && self.timeouts().get(&pk).is_some_and(|t| t.running(now_ms())) {
            return Some(PostRefused { reason: "this member is timed out in the Armada community", channel_wide: false, awaiting: false });
        }
        if f.ranked {
            let p = f.channel_permissions(&pk, &channel.id_hex);
            // A private channel lets in only those its overwrites name, and a
            // puppet is named by none: every post would be collapsed.
            if p & perm::VIEW_CHANNEL == 0 {
                return Some(PostRefused::channel("the Armada channel is private, and Discord members aren't let into it"));
            }
            if writer_bit(kind).is_some_and(|bit| p & bit == 0) {
                return Some(self.unwritable(&f, &channel.id_hex, &pk, kind, false, "Send Messages is denied to this member in the Armada channel"));
            }
        }
        None
    }

    /// [`ConcordClient::post_refusal`], reading the Channel's writer
    /// deliveries again first when `author` is refused for want of a key it
    /// may be owed: an Armada moderator's app delivers it once they're
    /// approved, and the bridge picks it up on their next message.
    pub async fn refusal(&self, channel: &ChannelView, author: &Keys, kind: u16) -> Option<PostRefused> {
        let refused = self.post_refusal(channel, author, kind)?;
        if !refused.awaiting {
            return Some(refused);
        }
        self.read_writer_deliveries(&channel.id_hex, author).await;
        self.post_refusal(channel, author, kind)
    }

    /// Why `pk` can't make a write of `kind` here: waiting on a writer key
    /// they're owed, waiting on approval when a plain Role would let them
    /// write here, or, when none would, `otherwise` for the whole Channel.
    fn unwritable(&self, f: &FoldedControl, channel_id_hex: &str, pk: &str, kind: u16, restricted: bool, otherwise: &'static str) -> PostRefused {
        if restricted && f.may_send_kind(pk, channel_id_hex, kind) {
            return PostRefused::awaiting("this member's Armada writer key hasn't been delivered yet");
        }
        let bit = writer_bit(kind).unwrap_or(perm::SEND_MESSAGES);
        let private = f.channels.get(channel_id_hex).is_some_and(|c| c.private);
        let approvable = f
            .roster
            .roles
            .iter()
            .any(|r| r.rank.is_some() && r.permissions & MANAGEMENT_BITS == 0 && f.roster.role_channel_permissions(r, channel_id_hex, private) & bit != 0);
        if approvable { PostRefused::awaiting("this member isn't approved to post in the Armada community yet") } else { PostRefused::channel(otherwise) }
    }

    /// Take the staff write key the primary's own Grant carries (CORD-04 §3),
    /// when the epoch is split and it isn't held. Nothing is stored: the Grant
    /// stays on the Control Plane, and each start takes it again.
    pub fn take_staff_key(&self) -> bool {
        let community = self.community();
        let Some(control_pk) = community.control_pk.clone() else { return false };
        if community.control_write_stream().is_some() {
            return false;
        }
        let Some(f) = self.folded() else { return false };
        let Some(root) = concord::grant::staff_key_from_grant(&f, &community.id(), &self.primary, community.root_epoch, &control_pk) else { return false };
        let mut next = (*community).clone();
        next.control_root = Some(root);
        self.set_community(next);
        true
    }

    /// Why the primary can't grant `role`, judged as readers will judge it.
    pub fn grant_blocked(&self, role: &Role) -> Option<GrantBlocked> {
        let Some(f) = self.folded() else { return Some(GrantBlocked::NoManageRoles) };
        let community = self.community();
        let held: Vec<String> = community.private_channels.iter().map(|c| c.id.clone()).collect();
        concord::grant::grant_blocked(&f, &self.primary_pk(), role, community.control_write_stream().is_some(), &held)
    }

    /// Grant `member` `role` as the primary, on top of what they hold.
    pub async fn grant_role(&self, member: &str, role: &Role) -> anyhow::Result<()> {
        let f = self.folded().context("no fold")?;
        let community = self.community();
        let rumor = concord::grant::plan_grant(&f, &community.id(), &self.primary_pk(), member, role)?;
        let stream = community.control_write_stream().context("no staff write key")?;
        let wrap = seal_edition(&rumor, &stream, &self.primary)?;
        self.relays.publish(&wrap).await
    }

    async fn publish_signed(&self, author: &Keys, kind: u16, content: String, tags: Vec<Vec<String>>) -> anyhow::Result<Event> {
        let tags = tags.into_iter().map(Tag::parse).collect::<Result<Vec<_>, _>>()?;
        let event = EventBuilder::new(Kind::Custom(kind), content).tags(tags).finalize(author)?;
        self.relays.publish(&event).await?;
        Ok(event)
    }

    /// The primary's kind-0 profile: the bridge is a public service, named
    /// wherever it's met. Puppets are named by their Nickname instead, inside
    /// the community only (`BridgeRouter`).
    pub async fn publish_profile(&self, author: &Keys, meta: &Value) -> anyhow::Result<()> {
        self.publish_signed(author, 0, meta.to_string(), vec![]).await.map(drop)
    }

    /// The NIP-17 DM relay list (kind 10050): where our giftwrap inbox lives,
    /// and so where a Direct Invite carrying a private-channel key is delivered.
    /// The community relays are the honest answer for a bridge: it is reachable
    /// about one community only, and already holds connections to exactly those.
    pub async fn publish_dm_relays(&self, author: &Keys, relays: &[String]) -> anyhow::Result<()> {
        let tags = relays.iter().map(|url| vec!["relay".to_string(), url.clone()]).collect();
        self.publish_signed(author, kinds::DM_RELAYS, String::new(), tags).await.map(drop)
    }

    /// Publish `author`'s Guestbook rumor at the live epoch, and hold it as read.
    pub async fn publish_guestbook(&self, rumor: &Rumor, author: &Keys) -> anyhow::Result<Event> {
        let community = self.community();
        let wrap = seal_and_wrap(rumor, Plane::Guestbook, &community.current_guestbook_stream(), author, WrapOptions::default())?;
        self.relays.publish(&wrap).await?;
        self.take_guestbook(&wrap, &community.guestbook_streams());
        Ok(wrap)
    }

    /// A Guestbook join (kind 3306) for an identity: the primary by default, or a
    /// puppet so bridged Discord users appear in the member list.
    pub async fn publish_join(&self, ms: u64, author: Option<&Keys>) -> anyhow::Result<Event> {
        let author = author.unwrap_or(&self.primary);
        let rumor = concord::guestbook::join(&author.public_key().to_hex(), ms, None);
        let wrap = seal_and_wrap(&rumor, Plane::Guestbook, &self.community().current_guestbook_stream(), author, WrapOptions::default())?;
        self.relays.publish(&wrap).await?;
        Ok(wrap)
    }

    /// The primary's kind-10304 command manifest. Replaceable, so boot
    /// republish is the update mechanism.
    pub async fn publish_manifest(&self, commands: &[BotCommand]) -> anyhow::Result<()> {
        let commands: Vec<Value> = commands
            .iter()
            .map(|c| {
                let args: Vec<Value> = c
                    .args
                    .iter()
                    .map(|a| {
                        let mut arg = json!({ "name": a.name, "type": a.kind, "description": a.description, "required": a.required });
                        if let Some(choices) = &a.choices {
                            arg["choices"] = json!(choices);
                        }
                        arg
                    })
                    .collect();
                json!({ "name": c.name, "description": c.description, "args": args })
            })
            .collect();
        let content = json!({ "v": 1, "commands": commands }).to_string();
        let primary = self.primary.clone();
        self.publish_signed(&primary, kinds::BOT_MANIFEST, content, vec![]).await.map(drop)
    }

    /// An ephemeral typing signal (kind 23311 in a 21059 wrap). Relays never
    /// store it, so failure is not worth surfacing.
    pub async fn send_typing(&self, channel: &ChannelView, author: &Keys, ms: u64) -> anyhow::Result<()> {
        // Typing moves to the writer address in a restricted Channel; a signal
        // of the moment that wouldn't stand is simply not sent.
        if self.post_refusal(channel, author, kinds::TYPING).is_some() {
            return Ok(());
        }
        let b = Binding { channel_id_hex: &channel.id_hex, epoch: channel.current().epoch };
        let (stream, writer_tags) = self.send_target(channel, author, kinds::TYPING);
        let mut rumor = concord::chat::typing(&b, &author.public_key().to_hex(), ms);
        if !writer_tags.is_empty() {
            rumor = Rumor::new(rumor.kind, rumor.content, rumor.tags.into_iter().chain(writer_tags).collect(), &rumor.pubkey, Some(ms), None);
        }
        let wrap = seal_and_wrap(&rumor, Plane::Chat, &stream, author, WrapOptions { ephemeral: true, ..Default::default() })?;
        self.relays.publish(&wrap).await
    }

    /// Publish a chat rumor into a channel: binding tags, author-signed seal,
    /// stream-signed wrap, any-accept broadcast. Returns both layers so the
    /// caller can persist the rumor id mapping.
    pub async fn send_chat(&self, channel: &ChannelView, msg: SendChat<'_>) -> anyhow::Result<(Rumor, Event)> {
        let pk = msg.author.public_key().to_hex();
        if self.is_banned(&pk) {
            bail!("author {pk} is banned in this community");
        }
        if let Some(refused) = self.refusal(channel, msg.author, msg.kind).await {
            return Err(refused.into());
        }
        let (stream, writer_tags) = self.send_target(channel, msg.author, msg.kind);
        let mut tags = concord::stream::channel_binding_tags(&channel.id_hex, channel.current().epoch);
        tags.extend(msg.tags);
        tags.extend(writer_tags);
        let rumor = Rumor::new(msg.kind, msg.content, tags, &pk, Some(msg.ms.unwrap_or_else(now_ms)), None);
        // The wrap's `p` is the author's derived wrap-owner key, not a random
        // one, so the puppet (any instance of this bridge holding its key) can
        // find and delete its own wraps later (CORD-01 §Deletions).
        let rumor_id = concord::hex32(&rumor.id).context("rumor id is 32 bytes")?;
        let owner = concord::derive::wrap_owner_key(msg.author.secret_key(), &stream.pk.to_bytes(), &rumor_id);
        let seal = seal_rumor(&rumor, Plane::Chat.seal_kind(), &stream.conv_key, msg.author)?;
        let wrap = wrap_seal(&seal, &stream, WrapOptions { p: Some(owner.public_key()), ..Default::default() })?;
        // Relays drop an event past 64 KB (CORD-02 Appendix B): refuse here,
        // where the caller can still say so, instead of losing it on the wire.
        if wrap.as_json().len() > MAX_EVENT_BYTES {
            bail!("the message is too large for a relay event once encrypted");
        }
        self.relays.publish(&wrap).await?;
        Ok((rumor, wrap))
    }

    /// Live-stream a channel's chat: a standing REQ across every held epoch's
    /// stream address, opened and binding-checked, deduped by rumor id.
    /// `on_cursor` is called per durable wrap that opened; it feeds catch-up.
    pub fn subscribe_channel(&self, channel: &ChannelView, on_chat: ChatHandler, on_cursor: Option<CursorHandler>) -> TaskGuard {
        // Live tail only: without a floor, relays replay stored history into
        // the router on every subscribe. Catch-up after downtime is cursor
        // work. A small overlap absorbs clock skew.
        let since = Timestamp::from_secs((now_ms() / 1000).saturating_sub(60));
        let filter = Filter::new().kinds([Kind::Custom(kinds::WRAP), Kind::Custom(kinds::WRAP_EPHEMERAL)]).authors(channel_addresses(channel)).since(since);
        let mut sub = self.relays.subscribe(vec![filter]);
        let channel = channel.clone();
        TaskGuard(tokio::spawn(async move {
            let mut seen = RecentIds::default();
            while let Some(wrap) = sub.recv().await {
                let Some(chat) = open_chat(&wrap, &channel) else { continue };
                if wrap.kind == Kind::Custom(kinds::WRAP)
                    && let Some(cursor) = &on_cursor
                {
                    cursor(wrap.pubkey.to_hex(), wrap.created_at.as_secs());
                }
                if !seen.insert(&chat.rumor.id) {
                    continue;
                }
                on_chat(chat);
            }
        }))
    }

    /// Bounded catch-up: every durable wrap on the channel's streams newer than
    /// `since_secs`, opened and sorted oldest first so the caller can replay
    /// them in order (the mapping table dedupes already-mirrored rumors).
    /// Returns the chats and when the newest of their wraps was made, the next cursor.
    pub async fn backfill_channel(&self, channel: &ChannelView, since_secs: u64, limit: usize) -> anyhow::Result<(Vec<OpenedChat>, Option<u64>)> {
        let filter = Filter::new().kind(Kind::Custom(kinds::WRAP)).authors(channel_addresses(channel)).since(Timestamp::from_secs(since_secs)).limit(limit);
        // Settled, not every relay: a relay that takes REQs and never answers
        // (relay.dreamith.to, 2026-11-11) made each catch-up wait out the whole
        // timeout, and a boot's two thousand of them took over an hour. What
        // this gives up is a post held only by a relay answering more than the
        // grace after the rest, which the ten-second timeout gave up past ten;
        // clients publish to every relay of a community.
        let read = self.relays.query_settled(vec![filter]).await?;
        anyhow::ensure!(read.whole, "no relay answered");
        // Not of one it can't open: that may be under a key that is still to come.
        let (mut chats, mut newest) = (Vec::new(), None);
        for wrap in &read.events {
            let Some(chat) = open_chat(wrap, channel) else { continue };
            chats.push(chat);
            newest = newest.max(Some(wrap.created_at.as_secs()));
        }
        chats.sort_by_key(|c| c.ms);
        Ok((chats, newest))
    }

    /// The Guestbook's address set and the filter reading it, whole: Joins,
    /// Leaves and Kicks from any time say who may post where (CORD-03 §1).
    fn guestbook_filter(&self) -> (Vec<StreamKey>, Filter) {
        let streams = self.community().guestbook_streams();
        let filter = Filter::new().kind(Kind::Custom(kinds::WRAP)).authors(streams.iter().map(|s| s.pk).collect::<Vec<_>>());
        (streams, filter)
    }

    /// Hold a Guestbook wrap: a Timeout in its book, anything else as an
    /// entry. Returns the entry when it is one not held before.
    fn take_guestbook(&self, wrap: &Event, streams: &[StreamKey]) -> Option<Opened> {
        let stream = streams.iter().find(|s| s.pk == wrap.pubkey)?;
        let opened = open_plane_wrap(wrap, stream, Plane::Guestbook).ok()?;
        let f = self.folded();
        let mut book = self.guestbook.write().unwrap_or_else(|e| e.into_inner());
        if opened.rumor.kind == kinds::TIMEOUT {
            // Any member can publish Timeouts: only a moderator's are kept once
            // there is a fold to say who that is; `timeouts` prunes the rest.
            book.timeouts.hold(opened, |a| f.as_ref().is_none_or(|f| f.moderates_members(a)));
            // A running Timeout silences its member's own Nicknames.
            book.generation += 1;
            return None;
        }
        if book.entries.contains_key(&wrap.id) {
            return None;
        }
        book.entries.insert(wrap.id, opened.clone());
        book.generation += 1;
        Some(opened)
    }

    /// Live-fold the Control Plane, so bans and channel changes apply to (nearly)
    /// the very next send.
    ///
    /// Re-folds are batched over [`CONTROL_REFOLD`]: the REQ has no `since`, so
    /// every relay replays the whole plane on subscribe, and folding once per
    /// arriving wrap made that replay quadratic. Each wrap is opened once, on
    /// arrival; a re-fold only replays the editions already opened.
    ///
    /// The same REQ follows the Guestbook's Timeouts: relays cap standing
    /// subscriptions, and a community's Control Plane and Guestbook are read
    /// together anyway.
    /// Follow the community's Refoundings with this client's own identity
    /// (see [`crate::key_intake::intake_base_rotations`]), taking the new root
    /// into its membership. Its channels then derive from the new root.
    pub async fn adopt_base_rotations(&self) -> crate::key_intake::BaseIntake {
        let Some(folded) = self.folded() else {
            return crate::key_intake::BaseIntake { community: (*self.community()).clone(), adopted: None, excluded: None };
        };
        let intake = crate::key_intake::intake_base_rotations(self.relays.as_ref(), &self.primary, &self.community(), &folded).await;
        if let Some(epoch) = intake.adopted {
            tracing::info!(community = %&intake.community.community_id[..8], epoch, "took the community's new root");
            self.set_community(intake.community.clone());
        }
        intake
    }

    /// Move this client's base (roots, Control Plane address) up to `other`'s,
    /// keeping its own channel keys. For the community's shared fold reader,
    /// which holds no identity that could open a rotation's blob: it takes the
    /// root a bridge verified. False when `other` is no newer: neither a later
    /// epoch nor a lower sibling root of the one held (CORD-06 §3).
    pub fn take_base_from(&self, other: &Membership) -> bool {
        let mine = self.community();
        if other.community_id != mine.community_id || root_order(other) <= root_order(&mine) {
            return false;
        }
        let mut next = (*mine).clone();
        next.held_roots = other.held_roots.clone();
        next.root = other.root.clone();
        next.root_epoch = other.root_epoch;
        next.control_pk = other.control_pk.clone();
        next.control_root = other.control_root.clone();
        self.set_community(next);
        // Read the new epoch's Control Plane and Guestbook as every member
        // does, and stop AUTHing as nothing.
        let mut keys = stream_keys(&self.community().control_streams());
        keys.extend(stream_keys(&self.community().guestbook_streams()));
        self.relays.register_auth_keys(keys);
        true
    }

    /// Follow a private channel's key while the bridge runs: its next
    /// rotations and its access deliveries. Each wrap arriving at one of those
    /// addresses re-runs the same vetted intake a start runs, and a key it
    /// takes for this channel swaps in this client's membership and calls
    /// `on_change`, so the caller can move its chat REQ.
    ///
    /// Without it a rotation (a ban, a revoke, an owner re-keying) left the
    /// bridge reading and writing the superseded epoch until its next restart:
    /// Armada's members moved to the new stream, and the channel went quiet in
    /// both directions while every bridge looked healthy.
    pub fn follow_channel_keys(self: &Arc<Self>, channel_id_hex: &str, on_change: Arc<dyn Fn() + Send + Sync>) -> TaskGuard {
        let me = Arc::downgrade(self);
        let channel = channel_id_hex.to_owned();
        TaskGuard::spawn(async move {
            let mut seen = RecentIds::default();
            let mut is_due = false;
            'resubscribe: loop {
                let Some(client) = me.upgrade() else { return };
                let Some(id) = concord::hex32(&channel) else { return };
                let streams = key_watch_streams(&client.community(), client.folded().as_deref(), &client.primary_pk(), &channel, &id);
                client.relays.register_auth_keys(crate::key_intake::auth_keys(&streams));
                let since = Timestamp::from_secs((now_ms() / 1000).saturating_sub(60));
                let filter = Filter::new().kind(Kind::Custom(kinds::WRAP)).authors(streams.iter().map(|s| s.pk).collect::<Vec<_>>()).since(since);
                let mut sub = client.relays.subscribe(vec![filter]);
                let addresses: Vec<PublicKey> = streams.iter().map(|s| s.pk).collect();
                drop(client);
                loop {
                    // Anyone who can reach these addresses can fill them faster than they
                    // are looked into, so what comes meanwhile only says to look again.
                    if !std::mem::take(&mut is_due) {
                        let Some(wrap) = sub.recv().await else { return };
                        // A resubscription replays the last minute; what was
                        // already read is no news.
                        if !seen.insert(&wrap.id.to_hex()) {
                            continue;
                        }
                    }
                    let Some(client) = me.upgrade() else { return };
                    let Some(folded) = client.folded() else { continue };
                    let held = client.community();
                    let intake = {
                        let intake = async {
                            // A rotation arrives as several chunks; let them land.
                            tokio::time::sleep(KEY_SETTLE).await;
                            crate::key_intake::intake_access_keys(client.relays.as_ref(), &client.primary, &held, &folded).await
                        };
                        let mut intake = std::pin::pin!(intake);
                        loop {
                            tokio::select! {
                                intake = &mut intake => break intake,
                                Some(wrap) = sub.recv() => is_due |= seen.insert(&wrap.id.to_hex()),
                            }
                        }
                    };
                    if !intake.learned.is_empty() {
                        let ours = intake.learned.contains(&channel);
                        client.set_community(crate::key_intake::only_for(&held, intake.community, &channel));
                        if ours {
                            tracing::info!(channel = %&channel[..8], "took a new key for the bridged channel while running");
                            on_change();
                        }
                    }
                    // A new epoch moves the next rotation's address.
                    if key_watch_streams(&client.community(), client.folded().as_deref(), &client.primary_pk(), &channel, &id).iter().map(|s| s.pk).ne(addresses.iter().copied()) {
                        continue 'resubscribe;
                    }
                }
            }
        })
    }

    ///
    /// `on_base` is called when a wrap lands at the next base rotation's
    /// address, in the same REQ: a Refounding is under way, and the caller
    /// follows it with each bridge's own identity (only they can open their
    /// blobs). The subscription names the addresses of the root held when it
    /// started, so the caller replaces it once a new root is taken.
    pub fn subscribe_control(self: &Arc<Self>, on_fold: Option<FoldHandler>, on_base: Option<Arc<dyn Fn() + Send + Sync>>) -> TaskGuard {
        let (guestbook, guestbook_filter) = self.guestbook_filter();
        // The next Refounding's address, and the held epoch's own, where a
        // lower sibling of it would land (CORD-06 §3).
        let community = self.community();
        let bases: Vec<StreamKey> =
            std::iter::once(community.next_base_rekey_address()).chain(community.current_base_rekey_address()).map(|g| (&g).into()).collect();
        self.relays.register_auth_keys(crate::key_intake::auth_keys(&bases));
        let since = Timestamp::from_secs((now_ms() / 1000).saturating_sub(60));
        let base_filter = Filter::new().kind(Kind::Custom(kinds::WRAP)).authors(bases.iter().map(|b| b.pk).collect::<Vec<_>>()).since(since);
        let mut sub = self.relays.subscribe(vec![self.control_filter(), guestbook_filter, base_filter]);
        let streams: Vec<PublicKey> = community.control_streams().iter().map(|s| s.pk).collect();
        let me = Arc::downgrade(self);
        TaskGuard(tokio::spawn(async move {
            let mut editions: HashMap<EventId, Edition> = HashMap::new();
            let mut pending = false;
            loop {
                let next = if pending {
                    match tokio::time::timeout(CONTROL_REFOLD, sub.recv()).await {
                        Ok(next) => next,
                        Err(_) => {
                            pending = false;
                            let Some(me) = me.upgrade() else { return };
                            // The subscription's own backlog is only the
                            // relays' newest few hundred: folded alone, a
                            // Community past that loses every Channel and
                            // Role defined before them a moment after a
                            // whole read found them. Its news goes on top of
                            // what whole reads found, and stays with it once
                            // one was made at the same root.
                            let all: Vec<Edition> = {
                                let mut synced = me.synced.write().unwrap_or_else(|e| e.into_inner());
                                if synced.streams == streams {
                                    synced.editions.extend(editions.drain());
                                }
                                synced.editions.iter().filter(|(id, _)| !editions.contains_key(id)).chain(&editions).map(|(_, e)| e.clone()).collect()
                            };
                            let folded = me.fold(&all);
                            if let Some(f) = &on_fold {
                                f(folded);
                            }
                            continue;
                        }
                    }
                } else {
                    sub.recv().await
                };
                let Some(wrap) = next else { return };
                if editions.contains_key(&wrap.id) {
                    continue;
                }
                if bases.iter().any(|b| b.pk == wrap.pubkey) {
                    if let Some(f) = &on_base {
                        f();
                    }
                    continue;
                }
                let Some(me) = me.upgrade() else { return };
                if guestbook.iter().any(|s| s.pk == wrap.pubkey) {
                    let entry = me.take_guestbook(&wrap, &guestbook);
                    let on_kick = me.on_kick.read().unwrap_or_else(|e| e.into_inner()).clone();
                    if let (Some(entry), Some(on_kick)) = (entry, on_kick)
                        && entry.rumor.kind == kinds::KICK
                    {
                        on_kick(&entry);
                    }
                    continue;
                }
                // Most of what is sent first is known.
                if me.synced.read().unwrap_or_else(|e| e.into_inner()).editions.contains_key(&wrap.id) {
                    continue;
                }
                if let Some(edition) = me.open_editions(std::slice::from_ref(&wrap)).pop() {
                    editions.insert(wrap.id, edition);
                    pending = true;
                }
            }
        }))
    }
}

/// What `send_chat` publishes.
pub struct SendChat<'a> {
    pub content: String,
    /// The signing identity; a puppet for bridged Discord users.
    pub author: &'a Keys,
    pub kind: u16,
    /// Extra tags (proxy, q/reply, imeta, ...).
    pub tags: Vec<Vec<String>>,
    /// Send time in epoch ms; defaults to now.
    pub ms: Option<u64>,
}

impl<'a> SendChat<'a> {
    pub fn message(author: &'a Keys, content: impl Into<String>) -> Self {
        SendChat { content: content.into(), author, kind: kinds::MESSAGE, tags: vec![], ms: None }
    }
}

/// Where a held private channel's next keys arrive: its upcoming rotations
/// and its access plane.
fn key_watch_streams(community: &Membership, folded: Option<&FoldedControl>, me: &str, channel_id_hex: &str, id: &concord::Bytes32) -> Vec<StreamKey> {
    let addresses = match folded {
        Some(f) => community.channel_rekey_addresses_with(f, me),
        None => community.channel_rekey_addresses(),
    };
    let mut streams: Vec<StreamKey> = addresses.into_iter().filter(|(_, c, _)| c == channel_id_hex).map(|(g, _, _)| (&g).into()).collect();
    streams.push((&community.access_plane(id)).into());
    streams
}

fn stream_keys(streams: &[StreamKey]) -> Vec<Keys> {
    streams.iter().filter_map(|s| s.sk.clone().map(Keys::new)).collect()
}
