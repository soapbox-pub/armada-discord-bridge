//! Relay access with Concord broadcast semantics: reads merge across every
//! community relay, and a publish succeeds when ANY relay accepts (Armada's
//! `broadcast`).
//!
//! Relays cap concurrent subscriptions per connection, and limit them per IP
//! besides; those caps are what every design here has to fit under. The
//! portal runs every community over one [`Hub`] — one connection per relay
//! for the whole process. Each community still subscribes twice (Control
//! Plane, and every bridged channel's stream keys), but relay-pool merges the
//! subscriptions of every community into a few REQs per connection and
//! routes events back by each one's own filters. One-shot queries are bounded
//! by the hub's query limit, inside what the merged REQs leave of the cap.
//!
//! Three alternatives failed in production on 2026-10-16. A hub per community
//! with a REQ per bridge put ~130 standing REQs on one socket for a community
//! of 63 bridged channels; the stock relays answered "too many concurrent REQs"
//! (a NOTICE, the REQ silently dropped) and "too many subscriptions" by the
//! thousand. A hub per bridge, as the TypeScript ran, is ~5,000 sockets for
//! 1340 channels: it ran out of file descriptors at 250 bridges, and opening
//! that many at once draws 429s from relays that limit connection rate. A hub
//! per community with two REQs each fit every connection's cap, but at 78
//! communities relay.dreamith.to's per-IP limit refused ~170 subscriptions a
//! boot, and kept refusing a few every minute after.
//!
//! NIP-42: relays that gate kind 1059 serve a REQ only to a connection that has
//! authenticated as every pubkey in its `authors`. Stream addresses are derived
//! keys the bridge holds, so their secrets are registered here and the pool
//! answers each challenge as all of them, scoped to the community's relays.
//! Key custody is not pooled by sharing a hub: the hub only opens connections
//! as these keys; which bridge may read which channel is `CommunityRuntime`'s.
//!
//! Every event is signature-checked before anyone sees it: relay-pool leaves
//! that to its consumer, and a relay is not trusted to have done it.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use nostr::prelude::*;
use relay_pool::{Pool, PoolEvent};
use tokio::sync::mpsc;

pub const QUERY_TIMEOUT: Duration = Duration::from_secs(10);
pub const PUBLISH_TIMEOUT: Duration = Duration::from_secs(8);
/// How long a settled query waits for the rest once one relay has answered.
/// Healthy relays answer well inside it (0.3-1s, 2026-10-16).
pub const SETTLE_GRACE: Duration = Duration::from_secs(2);

/// One-shot queries in flight per hub. Each is a REQ on every relay of the
/// hub, on top of its standing subscriptions: unbounded, a community's boot
/// (fold, Direct Invite scans, catch-up per bridge) put dozens on one socket
/// and met the same per-connection cap the standing REQs did.
pub const HUB_QUERY_CONCURRENCY: usize = 8;

/// The query limit of a hub every community shares. relay-pool keeps 18 REQs
/// open per connection and queues queries past that, but a queued query is
/// already spending its timeout: waiting here instead costs nothing. 12
/// leaves room for the merged standing REQs (a few per relay).
pub const SHARED_HUB_QUERY_CONCURRENCY: usize = 12;

/// Bound on the process-wide verified-signature memo.
const VERIFIED_MAX: usize = 200_000;

/// Every relay refused a publish (or none answered in time). Its own type so a
/// caller can tell relays pushing back, which is worth waiting out, from a
/// failure that will repeat however long it waits.
#[derive(Debug, thiserror::Error)]
#[error("no relay accepted event {id} ({tried} tried: {why})")]
pub struct PublishRejected {
    pub id: EventId,
    pub tried: usize,
    pub why: String,
}

impl PublishRejected {
    /// Whether `error`, anywhere in its chain, is a refused publish.
    pub fn in_chain(error: &anyhow::Error) -> bool {
        error.chain().any(|e| e.is::<PublishRejected>())
    }
}

/// The relay surface the Concord client needs. A trait so the router and
/// client tests can run against an in-memory wire.
#[async_trait]
pub trait RelayLike: Send + Sync {
    /// Merge results from every relay, deduped by id, newest first.
    async fn query(&self, filters: Vec<Filter>) -> anyhow::Result<Vec<Event>>;

    /// Like `query`, but stops waiting [`SETTLE_GRACE`] after the first relay
    /// answers; see [`Pool::query_settled`]. Only for a caller that hears
    /// what a late relay holds some other way, or can afford not to.
    async fn query_settled(&self, filters: Vec<Filter>) -> anyhow::Result<Vec<Event>> {
        self.query(filters).await
    }

    /// The first relay holding a match wins; see [`Pool::query_race`].
    async fn query_race(&self, filters: Vec<Filter>) -> Vec<Event> {
        self.query(filters).await.unwrap_or_default()
    }

    /// Any-accept broadcast; errors only when every relay refused.
    async fn publish(&self, event: &Event) -> anyhow::Result<()>;

    /// Standing REQ across relays, deduped by event id. Dropping the
    /// subscription ends it.
    fn subscribe(&self, filters: Vec<Filter>) -> Subscription;

    /// Keys to AUTH as on these relays (NIP-42), for streams this caller reads.
    fn register_auth_keys(&self, _keys: Vec<Keys>) {}
}

/// A live subscription; dropping it sends CLOSE.
///
/// The receiver is private on purpose. It used to be a public field, and a
/// task that read `sub.events` inside `async move` captured that field alone
/// (edition-2021 disjoint capture): the guard stayed behind in the calling
/// function and dropped when it returned, so every live subscription was
/// CLOSEd right after its REQ. In production that silenced Armada -> Discord
/// and live control folds for every bridge (2026-10-15). With only `recv`
/// exposed, reading events means owning the whole subscription.
pub struct Subscription {
    events: mpsc::UnboundedReceiver<Event>,
    _guard: Box<dyn Send + Sync>,
}

impl Subscription {
    pub fn new(events: mpsc::UnboundedReceiver<Event>, guard: impl Send + Sync + 'static) -> Self {
        Subscription { events, _guard: Box::new(guard) }
    }

    /// The next verified event; `None` once the subscription is gone.
    pub async fn recv(&mut self) -> Option<Event> {
        self.events.recv().await
    }
}

/// One shared set of relay connections, and the routing of its subscriptions.
pub struct Hub {
    pool: Pool,
    routes: Arc<Mutex<HashMap<String, mpsc::UnboundedSender<Event>>>>,
    queries: tokio::sync::Semaphore,
    /// Per kind of query: how many ran, the time they waited for a slot, and
    /// the time they held one. See [`Hub::take_query_report`].
    query_times: Mutex<HashMap<String, (u32, Duration, Duration)>>,
}

/// What a query asks for, coarsely: its mode, its first filter's kinds, and
/// whether it is addressed by `#p` (an inbox) or by `authors` (a plane).
fn query_label(mode: &str, filters: &[Filter]) -> String {
    let Some(f) = filters.first() else { return mode.to_owned() };
    let kinds = f.kinds.as_ref().map(|k| k.iter().map(|k| k.as_u16().to_string()).collect::<Vec<_>>().join("+")).unwrap_or_default();
    let by = if f.generic_tags.keys().any(|t| t.as_char() == 'p') {
        "#p"
    } else if f.authors.is_some() {
        "authors"
    } else if f.ids.is_some() {
        "ids"
    } else {
        "any"
    };
    format!("{mode} k{kinds} {by}{}", if filters.len() > 1 { format!(" +{}", filters.len() - 1) } else { String::new() })
}

/// The guard every hub made from then on dials through ([`guard_relays`]).
static RELAY_GUARD: OnceLock<relay_pool::AddressGuard> = OnceLock::new();

/// Dial every relay, from every hub made from now on, only at addresses `guard`
/// admits ([`relay_pool::Pool::guarded`]). Set once, at startup, before any hub
/// is made: the portal dials relays named by whoever pastes an invite.
pub fn guard_relays(guard: relay_pool::AddressGuard) {
    if RELAY_GUARD.set(guard).is_err() {
        tracing::warn!("the relay guard was already set; keeping the first");
    }
}

impl Hub {
    /// `auth` is the identity offered first on every challenge; further keys
    /// are added with [`Relays::register_auth_keys`].
    pub fn new(auth: Keys) -> Arc<Hub> {
        Hub::with_query_limit(auth, HUB_QUERY_CONCURRENCY)
    }

    /// A hub allowing `queries` one-shot queries in flight.
    pub fn with_query_limit(auth: Keys, queries: usize) -> Arc<Hub> {
        let (pool, rx) = match RELAY_GUARD.get() {
            Some(guard) => Pool::guarded(auth, guard.clone()),
            None => Pool::new(auth),
        };
        let routes: Arc<Mutex<HashMap<String, mpsc::UnboundedSender<Event>>>> = Arc::default();
        tokio::spawn(dispatch(rx, Arc::downgrade(&routes)));
        Arc::new(Hub { pool, routes, queries: tokio::sync::Semaphore::new(queries), query_times: Mutex::default() })
    }

    /// A handle reading and writing `urls` over this hub's connections.
    pub fn relays(self: &Arc<Self>, urls: Vec<String>) -> Relays {
        Relays { hub: self.clone(), urls }
    }

    pub fn connected(&self) -> Vec<String> {
        self.pool.connected()
    }

    pub fn stats(&self) -> std::collections::BTreeMap<String, relay_pool::RelayStats> {
        self.pool.stats()
    }

    /// Run one query under the hub's limit, recording its wait and hold.
    async fn timed<T>(&self, label: String, run: impl std::future::Future<Output = T>) -> anyhow::Result<T> {
        let asked = Instant::now();
        let _slot = self.queries.acquire().await?;
        let got = Instant::now();
        let out = run.await;
        let (waited, held) = (got - asked, got.elapsed());
        let mut times = self.query_times.lock().unwrap_or_else(|e| e.into_inner());
        let row = times.entry(label).or_default();
        row.0 += 1;
        row.1 += waited;
        row.2 += held;
        Ok(out)
    }

    /// The queries since the last report, the ones holding slots longest
    /// first: what a slow boot was waiting on. Resets the tally.
    pub fn take_query_report(&self) -> String {
        let times = std::mem::take(&mut *self.query_times.lock().unwrap_or_else(|e| e.into_inner()));
        let mut rows: Vec<_> = times.into_iter().collect();
        rows.sort_by_key(|(_, (_, _, held))| std::cmp::Reverse(*held));
        rows.iter()
            .take(10)
            .map(|(label, (n, waited, held))| format!("{label}: {n}x waited {:.0}s held {:.0}s", waited.as_secs_f64(), held.as_secs_f64()))
            .collect::<Vec<_>>()
            .join("; ")
    }
}

/// Route pool events to their subscriptions until the pool goes away.
async fn dispatch(mut rx: mpsc::UnboundedReceiver<PoolEvent>, routes: Weak<Mutex<HashMap<String, mpsc::UnboundedSender<Event>>>>) {
    while let Some(ev) = rx.recv().await {
        let PoolEvent::Event { sub_id, event, .. } = ev else { continue };
        let Some(routes) = routes.upgrade() else { return };
        if !verify_once(&event) {
            continue;
        }
        let tx = routes.lock().unwrap_or_else(|e| e.into_inner()).get(&sub_id).cloned();
        if let Some(tx) = tx {
            let _ = tx.send(event);
        }
    }
}

/// Verify an event's id and signature, remembering signatures already checked.
///
/// The id is recomputed every time — it is what binds the id to the content —
/// but a signature over an id is remembered: community history arrives once
/// per relay per reader, and re-verifying each copy was about a quarter of all
/// boot CPU in the TypeScript bridge (2026-09-24 profile).
pub fn verify_once(event: &Event) -> bool {
    static VERIFIED: Mutex<Option<HashSet<(EventId, Signature)>>> = Mutex::new(None);
    if !event.verify_id() {
        return false;
    }
    let key = (event.id, event.sig);
    {
        let memo = VERIFIED.lock().unwrap_or_else(|e| e.into_inner());
        if memo.as_ref().is_some_and(|m| m.contains(&key)) {
            return true;
        }
    }
    if !event.verify_signature() {
        return false;
    }
    let mut memo = VERIFIED.lock().unwrap_or_else(|e| e.into_inner());
    let memo = memo.get_or_insert_with(HashSet::new);
    if memo.len() >= VERIFIED_MAX {
        memo.clear();
    }
    memo.insert(key);
    true
}

/// A relay list over a shared [`Hub`].
#[derive(Clone)]
pub struct Relays {
    hub: Arc<Hub>,
    urls: Vec<String>,
}

impl Relays {
    pub fn urls(&self) -> &[String] {
        &self.urls
    }

    pub fn hub(&self) -> &Arc<Hub> {
        &self.hub
    }

    /// The same connections aimed at a different relay list.
    pub fn with_urls(&self, urls: Vec<String>) -> Relays {
        Relays { hub: self.hub.clone(), urls }
    }
}

/// Every event matching `filter`, newest first, past the cap relays put on
/// one REQ. A relay answers a bare filter with its newest few hundred and an
/// EOSE that doesn't say it stopped short, so a read that must be whole (the
/// Control Plane: lose its oldest editions and the Channels and Roles they
/// define are gone) asks again below the oldest timestamp it got, until a
/// page comes back empty. `until` is inclusive, so events sharing the
/// boundary second come back and are deduped. A page of nothing new means one
/// second holds more than a relay's whole page (real Control Planes put a few
/// dozen in a second at most): REQ can't reach the rest of that second, so the
/// read steps past it rather than stopping there.
pub async fn query_all_settled(relays: &dyn RelayLike, filter: Filter) -> anyhow::Result<Vec<Event>> {
    /// A backstop against a relay that ignores `until`.
    const MAX_PAGES: usize = 200;
    let mut seen: HashSet<EventId> = HashSet::new();
    let mut out: Vec<Event> = Vec::new();
    let mut until: Option<Timestamp> = None;
    for _ in 0..MAX_PAGES {
        let page_filter = match until {
            Some(t) => filter.clone().until(t),
            None => filter.clone(),
        };
        let page = relays.query_settled(vec![page_filter]).await?;
        let Some(oldest) = page.iter().map(|e| e.created_at).min() else { break };
        let before = out.len();
        out.extend(page.into_iter().filter(|e| seen.insert(e.id)));
        let next = if out.len() > before { oldest } else { Timestamp::from_secs(oldest.as_secs().saturating_sub(1)) };
        if until == Some(next) || oldest.as_secs() == 0 {
            break;
        }
        until = Some(next);
    }
    Ok(newest_first(out))
}

fn newest_first(mut events: Vec<Event>) -> Vec<Event> {
    events.sort_by_key(|e| std::cmp::Reverse(e.created_at));
    events
}

#[async_trait]
impl RelayLike for Relays {
    async fn query(&self, filters: Vec<Filter>) -> anyhow::Result<Vec<Event>> {
        let label = query_label("all", &filters);
        let events = self.hub.timed(label, self.hub.pool.query(&self.urls, filters, QUERY_TIMEOUT)).await?;
        Ok(newest_first(events.into_iter().filter(verify_once).collect()))
    }

    async fn query_settled(&self, filters: Vec<Filter>) -> anyhow::Result<Vec<Event>> {
        let label = query_label("settled", &filters);
        let events = self.hub.timed(label, self.hub.pool.query_settled(&self.urls, filters, QUERY_TIMEOUT, SETTLE_GRACE)).await?;
        Ok(newest_first(events.into_iter().filter(verify_once).collect()))
    }

    async fn query_race(&self, filters: Vec<Filter>) -> Vec<Event> {
        let label = query_label("race", &filters);
        let Ok(events) = self.hub.timed(label, self.hub.pool.query_race(&self.urls, filters, QUERY_TIMEOUT)).await else { return vec![] };
        newest_first(events.into_iter().filter(verify_once).collect())
    }

    async fn publish(&self, event: &Event) -> anyhow::Result<()> {
        match self.hub.pool.publish_any(&self.urls, event, PUBLISH_TIMEOUT).await {
            Ok(_) => Ok(()),
            Err(rejected) => {
                let why = rejected.iter().map(|(r, e)| format!("{r}: {e}")).collect::<Vec<_>>().join("; ");
                Err(PublishRejected { id: event.id, tried: self.urls.len(), why }.into())
            }
        }
    }

    fn subscribe(&self, filters: Vec<Filter>) -> Subscription {
        let sub_id = hex::encode(rand::random::<[u8; 12]>());
        let (tx, rx) = mpsc::unbounded_channel();
        self.hub.routes.lock().unwrap_or_else(|e| e.into_inner()).insert(sub_id.clone(), tx);
        self.hub.pool.subscribe(&sub_id, &self.urls, filters);
        Subscription::new(rx, Unsubscribe { hub: self.hub.clone(), sub_id })
    }

    fn register_auth_keys(&self, keys: Vec<Keys>) {
        self.hub.pool.register_auth_keys(&self.urls, keys);
    }
}

struct Unsubscribe {
    hub: Arc<Hub>,
    sub_id: String,
}

impl Drop for Unsubscribe {
    fn drop(&mut self) {
        self.hub.pool.unsubscribe(&self.sub_id);
        self.hub.routes.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.sub_id);
    }
}

/// An in-memory relay for tests: stores what is published, answers queries by
/// filter match, and delivers to standing subscriptions.
#[derive(Clone, Default)]
pub struct MemoryRelay {
    inner: Arc<Mutex<MemoryState>>,
}

#[derive(Default)]
struct MemoryState {
    events: Vec<Event>,
    subs: Vec<(u64, Vec<Filter>, mpsc::UnboundedSender<Event>)>,
    next_sub: u64,
    refuse: bool,
    max_subs: Option<usize>,
    refused_subs: usize,
    /// Serve giftwraps only to their address or recipient, once AUTHed as it.
    gated: bool,
    authed: std::collections::HashSet<PublicKey>,
    queries: usize,
    /// Answer at most this many events per filter, as real relays do.
    max_results: Option<usize>,
}

impl MemoryState {
    /// What a gated relay hands this connection: a kind-1059 wrap only when
    /// it has authenticated as the wrap's author or a `p`-tagged recipient.
    fn serves(&self, e: &Event) -> bool {
        if !self.gated || e.kind != Kind::GiftWrap {
            return true;
        }
        self.authed.contains(&e.pubkey) || e.tags.public_keys().any(|p| self.authed.contains(&p))
    }
}

/// Closes a memory subscription when dropped, as a real relay's CLOSE would:
/// a fake whose subscriptions outlive their handles hides exactly the bug of
/// dropping one too early.
struct MemoryUnsubscribe {
    state: Weak<Mutex<MemoryState>>,
    id: u64,
}

impl Drop for MemoryUnsubscribe {
    fn drop(&mut self) {
        if let Some(state) = self.state.upgrade() {
            state.lock().unwrap_or_else(|e| e.into_inner()).subs.retain(|(id, _, _)| *id != self.id);
        }
    }
}

impl MemoryRelay {
    pub fn new() -> Self {
        Self::default()
    }

    /// Everything published, oldest first.
    pub fn published(&self) -> Vec<Event> {
        self.inner.lock().unwrap().events.clone()
    }

    /// Refuse every publish from now on.
    pub fn refuse_publishes(&self, refuse: bool) {
        self.inner.lock().unwrap().refuse = refuse;
    }

    /// Refuse standing subscriptions past `max` at once, as real relays do per
    /// connection; a refused one is closed straight away.
    pub fn cap_subscriptions(&self, max: usize) {
        self.inner.lock().unwrap().max_subs = Some(max);
    }

    /// Answer at most `max` events per filter, newest first, as real relays
    /// cap a REQ (500 on ditto-relay and strfry's defaults).
    pub fn cap_results(&self, max: usize) {
        self.inner.lock().unwrap().max_results = Some(max);
    }

    /// Subscriptions refused for the cap so far.
    pub fn refused_subscriptions(&self) -> usize {
        self.inner.lock().unwrap().refused_subs
    }

    /// Standing subscriptions currently open.
    pub fn open_subscriptions(&self) -> usize {
        let mut st = self.inner.lock().unwrap();
        st.subs.retain(|(_, _, tx)| !tx.is_closed());
        st.subs.len()
    }

    /// One-shot queries answered so far.
    pub fn queries(&self) -> usize {
        self.inner.lock().unwrap().queries
    }

    /// Gate kind 1059 by NIP-42, as ditto-relay does by default: a wrap is
    /// served only to a connection authenticated as its author or recipient.
    pub fn gate_giftwraps(&self) {
        self.inner.lock().unwrap().gated = true;
    }

    /// Store an event as if published, delivering it to subscriptions.
    pub fn inject(&self, event: Event) {
        let mut st = self.inner.lock().unwrap();
        st.subs.retain(|(_, _, tx)| !tx.is_closed());
        let served = st.serves(&event);
        for (_, filters, tx) in &st.subs {
            if served && filters.iter().any(|f| f.match_event(&event, MatchEventOptions::default())) {
                let _ = tx.send(event.clone());
            }
        }
        st.events.push(event);
    }
}

#[async_trait]
impl RelayLike for MemoryRelay {
    async fn query(&self, filters: Vec<Filter>) -> anyhow::Result<Vec<Event>> {
        let mut st = self.inner.lock().unwrap();
        st.queries += 1;
        let mut out: Vec<Event> = Vec::new();
        for f in &filters {
            let mut matched: Vec<Event> =
                st.events.iter().filter(|e| st.serves(e) && f.match_event(e, MatchEventOptions::default())).cloned().collect();
            matched.sort_by_key(|e| std::cmp::Reverse(e.created_at));
            if let Some(limit) = f.limit {
                matched.truncate(limit);
            }
            if let Some(max) = st.max_results {
                matched.truncate(max);
            }
            for e in matched {
                if !out.iter().any(|o| o.id == e.id) {
                    out.push(e);
                }
            }
        }
        Ok(newest_first(out))
    }

    async fn publish(&self, event: &Event) -> anyhow::Result<()> {
        if self.inner.lock().unwrap().refuse {
            return Err(PublishRejected { id: event.id, tried: 1, why: "refusing".into() }.into());
        }
        self.inject(event.clone());
        Ok(())
    }

    fn subscribe(&self, filters: Vec<Filter>) -> Subscription {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut st = self.inner.lock().unwrap();
        st.subs.retain(|(_, _, tx)| !tx.is_closed());
        if st.max_subs.is_some_and(|max| st.subs.len() >= max) {
            st.refused_subs += 1;
            return Subscription::new(rx, ());
        }
        // Stored events first, as a relay replays them before EOSE: newest
        // first and, under a cap, only the newest of each filter's.
        let mut backlog: Vec<&Event> = Vec::new();
        for f in &filters {
            let mut matched: Vec<&Event> = st.events.iter().filter(|e| st.serves(e) && f.match_event(e, MatchEventOptions::default())).collect();
            matched.sort_by_key(|e| std::cmp::Reverse(e.created_at));
            if let Some(max) = st.max_results {
                matched.truncate(max);
            }
            for e in matched {
                if !backlog.iter().any(|b| b.id == e.id) {
                    backlog.push(e);
                }
            }
        }
        for e in backlog {
            let _ = tx.send(e.clone());
        }
        let id = st.next_sub;
        st.next_sub += 1;
        st.subs.push((id, filters, tx));
        Subscription::new(rx, MemoryUnsubscribe { state: Arc::downgrade(&self.inner), id })
    }

    fn register_auth_keys(&self, keys: Vec<Keys>) {
        self.inner.lock().unwrap().authed.extend(keys.iter().map(|k| k.public_key()));
    }
}
