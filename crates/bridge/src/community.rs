//! One community's presence on its relays, shared by every bridge into it.
//!
//! A community with 63 bridged channels is one Control Plane fold, one
//! control subscription and one chat subscription, not 63 of each: relays cap
//! subscriptions (see relays.rs for the designs that broke on that), and the
//! fold is the same work for every bridge of the community. Its connections
//! are the hub's, which the portal shares among every community.
//!
//! What is NOT shared is key custody. Each bridge keeps its own
//! [`Membership`]: letting the bot into a private channel is consent to mirror
//! that channel only, so pooling learned keys would let any bridge into the
//! community read a room it was never let into. Bridges linked since
//! 2026-12-22 share one bot npub, which can open every key vended to it; each
//! still keeps only its own channel's (`key_intake::only_for`). The merged REQ only names stream addresses; each arriving wrap is
//! opened against the view of each bridge that holds that stream, and no
//! other.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use concord::community::{ChannelView, Membership};
use concord::control::FoldedControl;
use concord::kinds;
use nostr::prelude::*;
use tokio::sync::{Notify, mpsc};

use crate::client::{ChatHandler, ConcordClient, CursorHandler, OpenedChat, TaskGuard, channel_addresses, now_ms, open_chat};
use crate::recent::RecentIds;
use crate::relays::RelayLike;

/// How long attach/detach/rekey changes are gathered before the chat REQ is
/// replaced. A boot attaches a community's bridges one after another, and a
/// replacement per attach would be a REQ per bridge again, only spread out.
pub const RESUBSCRIBE_SETTLE: Duration = Duration::from_millis(500);

/// Stream addresses per filter of the merged chat REQ. Some relays cap the
/// size of one filter's `authors`; filters within a REQ are not the scarce
/// resource that standing REQs are.
const AUTHORS_PER_FILTER: usize = 100;

/// How far back chat is read as a bridge attaches: its sender's clock may be behind.
const ATTACH_OVERLAP_SECS: u64 = 60;

/// How far before the newest it had a replaced chat REQ goes on: a relay may be behind too.
const REPLACE_OVERLAP_SECS: u64 = 300;

/// The most chat kept that a bridge couldn't open, and in bytes.
const UNOPENED_MAX: usize = 200;
const UNOPENED_BYTES: usize = 1024 * 1024;

struct Member {
    token: u64,
    client: Arc<ConcordClient>,
    channel_id: String,
    view: ChannelView,
    /// When it starts: what is older is for its catch-up, or not for it at all. The chat
    /// REQ goes back further than that for the bridges it had.
    from: u64,
    /// See [`Attachment::caught_up`].
    caught_up: bool,
    /// Outlives any one REQ, each of which replays some.
    seen: RecentIds,
    on_chat: ChatHandler,
}

pub struct CommunityRuntime {
    me: Weak<CommunityRuntime>,
    control: Arc<ConcordClient>,
    on_cursor: Option<CursorHandler>,
    members: Mutex<HashMap<String, Member>>,
    next_token: Mutex<u64>,
    chat: Mutex<Option<ChatReq>>,
    /// When the newest wrap of chat was made, in seconds.
    newest_chat: AtomicU64,
    /// The newest chat a bridge it is for couldn't open: a restricted Channel's writers keep
    /// their addresses when its key moves, and the bridge has the new one only later.
    unopened: Mutex<VecDeque<Event>>,
    resubscribe: Arc<Notify>,
    /// The control REQ, replaced when the community takes a new root: it
    /// names the old root's Control Plane, Guestbook and next rotation address.
    control_sub: Mutex<Option<TaskGuard>>,
    /// Woken when a wrap lands at the next base rotation's address.
    refound: Arc<Notify>,
    /// Told the id of each attached bridge a Refounding removed.
    on_excluded: Mutex<Option<ExcludedHandler>>,
    /// Told the id of each attached bridge a moderator kicked.
    on_kicked: Mutex<Option<ExcludedHandler>>,
    /// What each base rotation address held when last fetched for a start.
    base_wraps: tokio::sync::Mutex<HashMap<PublicKey, (Instant, Vec<Event>)>>,
    tasks: Mutex<Vec<TaskGuard>>,
}

/// The one REQ for the chat of every attached bridge.
struct ChatReq {
    /// The stream addresses it names.
    pks: BTreeSet<PublicKey>,
    ask: mpsc::UnboundedSender<Vec<Filter>>,
    _pump: TaskGuard,
}

/// Called with a bridge id when a Refounding left that bridge out.
pub type ExcludedHandler = Arc<dyn Fn(String) + Send + Sync>;

/// How long a start may reuse what a base rotation address held when another
/// start of the same community fetched it. A Refounding landing meanwhile is
/// heard by the control REQ, whose follow-up fetches afresh.
const BASE_WRAPS_FRESH: Duration = Duration::from_secs(120);

/// How long until a Control Plane that no relay was read to the end of is read again, and
/// at most, as that doubles.
const REREAD_MIN: Duration = Duration::from_secs(30);
const REREAD_MAX: Duration = Duration::from_secs(3600);

/// How long the bridges that followed a Refounding wait for the others to, at most, before
/// their chat is read at its new addresses.
const REFOUND_REFRESH: Duration = Duration::from_secs(60);

/// How long a Refounding's chunks are given to land before it is read.
const REFOUND_SETTLE: Duration = Duration::from_millis(1500);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Where a bridged channel's posts arrive: its read streams and, once a
/// Writers ledger restricts it, each writer address.
fn stream_pks(view: &ChannelView) -> Vec<PublicKey> {
    channel_addresses(view)
}

/// What the chat REQ asks for: the addresses it already `named` from `read_to` on, and one
/// that is new from when its bridge started (`from`), as the bridge may come to have its key
/// long after others post there.
fn chat_filters(from: &BTreeMap<PublicKey, u64>, named: &BTreeSet<PublicKey>, read_to: u64) -> Vec<Filter> {
    let (named, new): (Vec<_>, Vec<_>) = from.iter().map(|(pk, from)| (*pk, *from)).partition(|(pk, _)| named.contains(pk));
    let start = new.iter().map(|(_, from)| *from).min().unwrap_or_default();
    let ask = |pks: Vec<(PublicKey, u64)>, since: u64| {
        let of = Filter::new().kinds([Kind::Custom(kinds::WRAP), Kind::Custom(kinds::WRAP_EPHEMERAL)]).since(Timestamp::from_secs(since));
        pks.chunks(AUTHORS_PER_FILTER).map(|chunk| of.clone().authors(chunk.iter().map(|(pk, _)| *pk))).collect::<Vec<_>>()
    };
    [ask(named, read_to), ask(new, start)].concat()
}

impl CommunityRuntime {
    /// Fold the community's Control Plane from `base` (any member's
    /// membership; only its base is read) and keep it folded live.
    /// `on_cursor` is called per durable chat wrap that opened for a bridge that has
    /// [caught up](Attachment::caught_up).
    pub async fn open(base: Membership, relays: Arc<dyn RelayLike>, on_cursor: Option<CursorHandler>) -> anyhow::Result<Arc<CommunityRuntime>> {
        let control = ConcordClient::new(base, relays, Keys::generate());
        control.sync_control().await?;
        // CORD-05 §1 authenticates the root BEFORE a join is persisted, so the
        // gate is where an invite is accepted (the portal's wizard), not here:
        // everything opened here is a join already made. Refusing here took
        // down 621 bridges on communities imported before the owner signed
        // genesis metadata — their op-signed planes hold no owner anchor, and
        // their roots were genuine. Reported, so it stays visible.
        if control.root_verdict() == concord::community::RootVerdict::Forged {
            tracing::warn!(community = %control.community().community_id, "no owner anchor opens under this community's root");
        }
        let rt = Arc::new_cyclic(|me| CommunityRuntime {
            me: me.clone(),
            control,
            on_cursor,
            members: Mutex::default(),
            next_token: Mutex::new(0),
            chat: Mutex::new(None),
            newest_chat: AtomicU64::new(0),
            unopened: Mutex::default(),
            resubscribe: Arc::default(),
            control_sub: Mutex::new(None),
            refound: Arc::default(),
            on_excluded: Mutex::new(None),
            on_kicked: Mutex::new(None),
            base_wraps: tokio::sync::Mutex::default(),
            tasks: Mutex::default(),
        });
        let weak = Arc::downgrade(&rt);
        rt.control.set_on_kick(Arc::new(move |kick| {
            if let Some(rt) = weak.upgrade() {
                rt.on_kick(kick);
            }
        }));
        rt.restart_control();
        let (weak, notify) = (Arc::downgrade(&rt), rt.resubscribe.clone());
        let resubscriber = TaskGuard::spawn(async move {
            loop {
                notify.notified().await;
                tokio::time::sleep(RESUBSCRIBE_SETTLE).await;
                let Some(rt) = weak.upgrade() else { return };
                rt.resubscribe_now();
            }
        });
        let (weak, notify) = (Arc::downgrade(&rt), rt.refound.clone());
        let refounder = TaskGuard::spawn(async move {
            loop {
                notify.notified().await;
                tokio::time::sleep(REFOUND_SETTLE).await;
                let Some(rt) = weak.upgrade() else { return };
                rt.follow_refounding().await;
            }
        });
        let (weak, notify) = (Arc::downgrade(&rt), rt.control.cut_short().clone());
        let rereader = TaskGuard::spawn(async move {
            let mut pause = REREAD_MIN;
            loop {
                let whole_since = Instant::now();
                notify.notified().await;
                if whole_since.elapsed() > REREAD_MAX {
                    pause = REREAD_MIN;
                }
                tokio::time::sleep(pause).await;
                pause = (pause * 2).min(REREAD_MAX);
                let Some(rt) = weak.upgrade() else { return };
                if let Err(error) = rt.control.sync_control().await {
                    tracing::warn!(error = %format!("{error:#}"), "reading the control plane again failed");
                }
                rt.refresh_views();
            }
        });
        *lock(&rt.tasks) = vec![resubscriber, refounder, rereader];
        Ok(rt)
    }

    /// (Re)open the control REQ on the root the fold reader holds now.
    fn restart_control(&self) {
        let weak = self.me.clone();
        let refound = self.refound.clone();
        let sub = self.control.subscribe_control(
            Some(Arc::new(move |_| {
                if let Some(rt) = weak.upgrade() {
                    rt.refresh_views();
                }
            })),
            Some(Arc::new(move || refound.notify_one())),
        );
        *lock(&self.control_sub) = Some(sub);
    }

    /// Who to tell when a Refounding removes an attached bridge.
    pub fn set_on_excluded(&self, handler: ExcludedHandler) {
        *lock(&self.on_excluded) = Some(handler);
    }

    /// Who to tell when a moderator kicks an attached bridge.
    pub fn set_on_kicked(&self, handler: ExcludedHandler) {
        *lock(&self.on_kicked) = Some(handler);
    }

    /// A Kick arrived: each attached bridge whose identity it names, and which
    /// it removed as the Guestbook stands (authorized, and not followed by a
    /// Join of its own), is reported.
    fn on_kick(&self, kick: &concord::stream::Opened) {
        let Some(target) = kick.rumor.tag_value("p").map(str::to_lowercase) else { return };
        let kicked: Vec<String> = lock(&self.members)
            .iter()
            .filter(|(_, m)| m.client.primary_pk() == target && m.client.member_state(&target) == Some(concord::guestbook::MemberState::Kick))
            .map(|(id, _)| id.clone())
            .collect();
        let handler = lock(&self.on_kicked).clone();
        for id in kicked {
            tracing::warn!(bridge = %id, "a moderator kicked this bridge from its community");
            if let Some(handler) = &handler {
                handler(id);
            }
        }
    }

    /// A Refounding landed: each attached bridge follows it with its own
    /// identity, since only it can open its blob, and the first new root one
    /// takes moves the shared fold. A bridge left out is reported: it holds
    /// only planes the community has left, so nothing it mirrors would reach
    /// anyone.
    pub async fn follow_refounding(&self) {
        let members: Vec<(String, Arc<ConcordClient>)> = lock(&self.members).iter().map(|(id, m)| (id.clone(), m.client.clone())).collect();
        let mut excluded = Vec::new();
        let mut refreshed = Instant::now();
        for (id, client) in members {
            // One after another may take longer than a chat REQ goes back.
            if refreshed.elapsed() > REFOUND_REFRESH {
                self.refresh_views();
                refreshed = Instant::now();
            }
            let intake = client.adopt_base_rotations().await;
            if intake.adopted.is_some()
                && let Err(error) = self.adopt_base(&intake.community).await
            {
                tracing::warn!(error = %format!("{error:#}"), "refolding at the new root failed; the live subscription will catch up");
            }
            if intake.excluded.is_some() {
                excluded.push(id);
            }
        }
        let handler = lock(&self.on_excluded).clone();
        for id in excluded {
            tracing::warn!(bridge = %id, "a Refounding removed this bridge from its community");
            if let Some(handler) = &handler {
                handler(id);
            }
        }
        self.refresh_views();
    }

    /// Follow the community's Refoundings for a starting bridge, with its own
    /// key, from wraps this community fetched for its other starts.
    ///
    /// Every bridge into a community asks the same rotation address, and a
    /// boot starts them back to back: per bridge, it was the slowest stage of
    /// a start (0.59s, 2208 times, 2026-11-11). One fetch per address now
    /// serves them all. Live following (`follow_refounding`) never reads
    /// from here.
    pub async fn intake_base_rotations(&self, identity: &Keys, community: &Membership, folded: &FoldedControl) -> crate::key_intake::BaseIntake {
        let relays = self.relays().clone();
        crate::key_intake::walk_base_rotations(
            |address| {
                let relays = relays.clone();
                async move {
                    // Held across the fetch, so the community's other starts wait
                    // for this one rather than all asking at once.
                    let mut cache = self.base_wraps.lock().await;
                    if let Some((at, wraps)) = cache.get(&address.pk)
                        && at.elapsed() < BASE_WRAPS_FRESH
                    {
                        return wraps.clone();
                    }
                    let wraps = crate::key_intake::fetch_base_rotations(relays.as_ref(), address.clone()).await;
                    cache.insert(address.pk, (Instant::now(), wraps.clone()));
                    wraps
                }
            },
            identity,
            community,
            folded,
        )
        .await
    }

    /// Move the shared fold to a root a bridge verified (its own rotation
    /// blob, judged against this fold): re-subscribe to the new epoch's
    /// Control Plane, Guestbook and next rotation address, and refold. False
    /// when `from` holds no newer root. Never from an invite's word alone: a
    /// bundle can name any root, and this fold serves every bridge here.
    pub async fn adopt_base(&self, from: &Membership) -> anyhow::Result<bool> {
        if !self.control.take_base_from(from) {
            return Ok(false);
        }
        self.restart_control();
        self.control.sync_control().await?;
        self.refresh_views();
        Ok(true)
    }

    pub fn relays(&self) -> &Arc<dyn RelayLike> {
        self.control.relays()
    }

    pub fn folded(&self) -> Option<Arc<FoldedControl>> {
        self.control.folded()
    }

    /// A client for one bridge: its own membership and identity, this
    /// community's relays and fold.
    pub fn client_for(&self, membership: Membership, primary: Keys) -> Arc<ConcordClient> {
        ConcordClient::sharing_fold(membership, primary, &self.control)
    }

    /// Bridges attached.
    pub fn bridges(&self) -> usize {
        lock(&self.members).len()
    }

    /// Start delivering `channel`'s chat to `on_chat`, read with `client`'s
    /// keys. Delivery ends when the returned attachment drops.
    pub fn attach(self: &Arc<Self>, bridge_id: &str, client: Arc<ConcordClient>, channel: ChannelView, on_chat: ChatHandler) -> Attachment {
        let token = {
            let mut next = lock(&self.next_token);
            *next += 1;
            *next
        };
        let from = (now_ms() / 1000).saturating_sub(ATTACH_OVERLAP_SECS);
        let member = Member { token, client, channel_id: channel.id_hex.clone(), view: channel, from, caught_up: false, seen: RecentIds::default(), on_chat };
        lock(&self.members).insert(bridge_id.to_owned(), member);
        self.resubscribe.notify_one();
        Attachment { runtime: self.clone(), bridge_id: bridge_id.to_owned(), token }
    }

    /// Re-read every attached bridge's channel: a bridge's client took a new
    /// key (see `ConcordClient::follow_channel_keys`).
    pub fn refresh(&self) {
        self.refresh_views();
    }

    /// Follow a rekey: the fold changed, and a bridge whose channel now has a
    /// different stream set would go silent on a REQ pinned to the old one.
    fn refresh_views(&self) {
        let mut changed = false;
        for (id, m) in lock(&self.members).iter_mut() {
            // Channel left the fold: severance detection is separate work.
            let Some(fresh) = m.client.channel(&m.channel_id) else { continue };
            if stream_pks(&fresh) != stream_pks(&m.view) {
                m.view = fresh;
                changed = true;
                tracing::info!(bridge = %id, "stream keys or writer addresses moved; chat subscription refreshed");
            } else {
                // Same addresses, newer metadata (a rename, a sealed name opened).
                m.view = fresh;
            }
        }
        if changed {
            self.resubscribe.notify_one();
            // The relays send these to the replaced REQ again, but it had them already.
            let unopened = std::mem::take(&mut *lock(&self.unopened));
            unopened.iter().for_each(|wrap| self.deliver(wrap));
        }
    }

    /// Have the chat REQ name every attached stream, if that set changed.
    ///
    /// Live tail only: without a `since`, relays replay stored history into the router
    /// on every subscribe. Catch-up after downtime is cursor work. But one that is
    /// replaced goes on from what was last read, not from now: a relay out of reach since
    /// then is asked for the new one alone once it is back.
    pub fn resubscribe_now(&self) {
        let mut from: BTreeMap<PublicKey, u64> = BTreeMap::new();
        for m in lock(&self.members).values() {
            for pk in stream_pks(&m.view) {
                from.entry(pk).and_modify(|from| *from = m.from.min(*from)).or_insert(m.from);
            }
        }
        let pks: BTreeSet<PublicKey> = from.keys().copied().collect();
        let mut chat = lock(&self.chat);
        if chat.as_ref().is_some_and(|chat| chat.pks == pks) {
            return;
        }
        if pks.is_empty() {
            *chat = None;
            return;
        }
        let filters = match &*chat {
            Some(chat) => chat_filters(&from, &chat.pks, self.newest_chat.load(Ordering::Relaxed).saturating_sub(REPLACE_OVERLAP_SECS)),
            None => {
                self.newest_chat.store(from.values().copied().min().unwrap_or_default(), Ordering::Relaxed);
                chat_filters(&from, &BTreeSet::new(), 0)
            }
        };
        if let Some(chat) = &mut *chat && chat.ask.send(filters.clone()).is_ok() {
            chat.pks = pks;
            return;
        }
        let mut sub = self.relays().subscribe(filters);
        let (ask, mut asked) = mpsc::unbounded_channel();
        let weak = self.me.clone();
        let pump = TaskGuard::spawn(async move {
            loop {
                tokio::select! {
                    wrap = sub.recv() => {
                        let (Some(wrap), Some(rt)) = (wrap, weak.upgrade()) else { return };
                        rt.deliver(&wrap);
                    }
                    Some(filters) = asked.recv() => sub.replace(filters),
                }
            }
        });
        *chat = Some(ChatReq { pks, ask, _pump: pump });
    }

    fn deliver(&self, wrap: &Event) {
        // One dated ahead would have the next REQ pass over what comes until then.
        self.newest_chat.fetch_max(wrap.created_at.as_secs().min(now_ms() / 1000), Ordering::Relaxed);
        let mut out: Vec<(ChatHandler, OpenedChat)> = Vec::new();
        let is_durable = wrap.kind == Kind::Custom(kinds::WRAP);
        let (mut is_read, mut unopened) = (false, false);
        {
            let mut members = lock(&self.members);
            for m in members.values_mut() {
                if wrap.created_at.as_secs() < m.from || !stream_pks(&m.view).contains(&wrap.pubkey) {
                    continue;
                }
                let Some(chat) = open_chat(wrap, &m.view) else {
                    unopened = true;
                    continue;
                };
                is_read |= m.caught_up;
                if m.seen.insert(&chat.rumor.id) {
                    out.push((m.on_chat.clone(), chat));
                }
            }
            // Before the views can change, which has what is kept tried again.
            if unopened && is_durable {
                let mut kept = lock(&self.unopened);
                kept.push_back(wrap.clone());
                while kept.len() > UNOPENED_MAX || kept.iter().map(|wrap| wrap.content.len()).sum::<usize>() > UNOPENED_BYTES {
                    kept.pop_front();
                }
            }
        }
        if is_read
            && is_durable
            && let Some(cursor) = &self.on_cursor
        {
            cursor(wrap.pubkey.to_hex(), wrap.created_at.as_secs());
        }
        // Handlers run outside the lock: they may attach or detach.
        for (on_chat, chat) in out {
            on_chat(chat);
        }
    }
}

/// One bridge's place in a [`CommunityRuntime`]; dropping it detaches.
pub struct Attachment {
    runtime: Arc<CommunityRuntime>,
    bridge_id: String,
    token: u64,
}

impl Attachment {
    /// Have live chat move the bridge's cursor from now on. Before it has caught up that
    /// would leave out what it missed, should it be started again first.
    pub fn caught_up(&self) {
        if let Some(m) = lock(&self.runtime.members).get_mut(&self.bridge_id).filter(|m| m.token == self.token) {
            m.caught_up = true;
        }
    }

    /// The bridge's channel as currently keyed (follows rekeys).
    pub fn channel(&self) -> Option<ChannelView> {
        lock(&self.runtime.members).get(&self.bridge_id).filter(|m| m.token == self.token).map(|m| m.view.clone())
    }
}

impl Drop for Attachment {
    fn drop(&mut self) {
        let mut members = lock(&self.runtime.members);
        // A re-attach under the same id replaced us; it is not ours to remove.
        if members.get(&self.bridge_id).is_some_and(|m| m.token == self.token) {
            members.remove(&self.bridge_id);
            drop(members);
            self.runtime.resubscribe.notify_one();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_address_is_read_from_when_its_bridge_started() {
        let pks: Vec<PublicKey> = (0..AUTHORS_PER_FILTER as u64 + 3).map(|_| Keys::generate().public_key()).collect();
        let asked = |filters: Vec<Filter>| filters.iter().map(|f| (f.authors.as_ref().unwrap().len(), f.since.unwrap().as_secs())).collect::<Vec<_>>();
        let from: BTreeMap<PublicKey, u64> = pks.iter().zip(1_000..).map(|(pk, from)| (*pk, from)).collect();
        assert_eq!(asked(chat_filters(&from, &BTreeSet::new(), 0)), [(AUTHORS_PER_FILTER, 1_000), (3, 1_000)]);
        // The first two are new to a REQ that had the others.
        let named: BTreeSet<PublicKey> = pks[2..].iter().copied().collect();
        assert_eq!(asked(chat_filters(&from, &named, 9_000)), [(AUTHORS_PER_FILTER, 9_000), (1, 9_000), (2, 1_000)]);
        assert_eq!(asked(chat_filters(&from, &pks.iter().copied().collect(), 9_000)), [(AUTHORS_PER_FILTER, 9_000), (3, 9_000)]);
    }
}
