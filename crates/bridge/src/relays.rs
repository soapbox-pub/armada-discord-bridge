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
//! relay-pool checks every event's id and signature before anyone sees it: a
//! relay is not trusted to have done it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use nostr::prelude::*;
pub use relay_pool::Read;
use relay_pool::{Limits, Pool, PoolEvent};
use tokio::sync::{Semaphore, mpsc};

pub const QUERY_TIMEOUT: Duration = Duration::from_secs(10);
pub const PUBLISH_TIMEOUT: Duration = Duration::from_secs(8);
/// How long a settled query waits for the rest once one relay has answered.
/// Healthy relays answer well inside it (0.3-1s, 2026-10-16).
pub const SETTLE_GRACE: Duration = Duration::from_secs(2);
/// All that a whole read may take, which has to fit in a stage of a bridge's start.
pub const READ_TIMEOUT: Duration = Duration::from_secs(60);
/// What a whole read may hold, a dozen of which may run at once.
pub const READ_BYTES: usize = 64 << 20;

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

/// Whole reads in flight per relay list. Whoever runs a community's relays can have each
/// take, and hold, all that one may.
const RELAYS_READ_CONCURRENCY: usize = 4;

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
    async fn query_settled(&self, filters: Vec<Filter>) -> anyhow::Result<Read>;

    /// Every event `filter` matches, newest first, past the cap that relays put on one
    /// REQ; see [`Pool::query_all`]. For a read that must be whole: without the Control
    /// Plane's oldest editions, the Channels and Roles they define are gone.
    async fn query_all(&self, filter: Filter) -> anyhow::Result<Read>;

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
    req: Box<dyn StandingReq>,
}

/// The REQ of a [`Subscription`], which ends as it is dropped.
pub trait StandingReq: Send + Sync {
    /// Have it ask for `filters` from now on.
    fn replace(&self, filters: Vec<Filter>);
}

impl Subscription {
    pub fn new(events: mpsc::UnboundedReceiver<Event>, req: impl StandingReq + 'static) -> Self {
        Subscription { events, req: Box::new(req) }
    }

    /// The next verified event; `None` once the subscription is gone.
    pub async fn recv(&mut self) -> Option<Event> {
        self.events.recv().await
    }

    /// Ask for `filters` instead, which loses nothing that is already on its way.
    pub fn replace(&self, filters: Vec<Filter>) {
        self.req.replace(filters);
    }
}

/// One shared set of relay connections, and the routing of its subscriptions.
pub struct Hub {
    pool: Pool,
    routes: Arc<Mutex<HashMap<String, mpsc::UnboundedSender<Event>>>>,
    queries: Semaphore,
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
        Arc::new(Hub { pool, routes, queries: Semaphore::new(queries), query_times: Mutex::default() })
    }

    /// A handle reading and writing `urls` over this hub's connections.
    pub fn relays(self: &Arc<Self>, urls: Vec<String>) -> Relays {
        Relays { hub: self.clone(), urls, reads: Arc::new(Semaphore::new(RELAYS_READ_CONCURRENCY)) }
    }

    pub fn connected(&self) -> Vec<String> {
        self.pool.connected()
    }

    pub fn stats(&self) -> std::collections::BTreeMap<String, relay_pool::RelayStats> {
        self.pool.stats()
    }

    /// Run one query under the hub's limit, recording its wait and hold. A whole read that
    /// takes longer than any other query may goes on without its slot: a few of those, on
    /// relays made for it, would keep every other community waiting.
    async fn timed<T>(&self, label: String, run: impl Future<Output = T>) -> anyhow::Result<T> {
        let asked = Instant::now();
        let slot = self.queries.acquire().await?;
        let got = Instant::now();
        let mut run = std::pin::pin!(run);
        let out = match tokio::time::timeout(QUERY_TIMEOUT, &mut run).await {
            Ok(out) => out,
            Err(_) => {
                drop(slot);
                run.await
            }
        };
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
        let tx = routes.lock().unwrap_or_else(|e| e.into_inner()).get(&sub_id).cloned();
        if let Some(tx) = tx {
            let _ = tx.send(event);
        }
    }
}

/// A relay list over a shared [`Hub`].
#[derive(Clone)]
pub struct Relays {
    hub: Arc<Hub>,
    urls: Vec<String>,
    /// Shared with its clones: see [`RELAYS_READ_CONCURRENCY`].
    reads: Arc<Semaphore>,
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
        Relays { hub: self.hub.clone(), urls, reads: self.reads.clone() }
    }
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
        Ok(newest_first(events))
    }

    async fn query_settled(&self, filters: Vec<Filter>) -> anyhow::Result<Read> {
        let label = query_label("settled", &filters);
        let read = self.hub.timed(label, self.hub.pool.query_settled(&self.urls, filters, QUERY_TIMEOUT, SETTLE_GRACE)).await?;
        Ok(Read { events: newest_first(read.events), ..read })
    }

    async fn query_all(&self, filter: Filter) -> anyhow::Result<Read> {
        let label = query_label("whole", std::slice::from_ref(&filter));
        let limits = Limits { page: QUERY_TIMEOUT, grace: Some(SETTLE_GRACE), total: READ_TIMEOUT, bytes: READ_BYTES };
        let _slot = self.reads.acquire().await?;
        let read = self.hub.timed(label, self.hub.pool.query_all(&self.urls, filter, limits)).await?;
        Ok(Read { events: newest_first(read.events), ..read })
    }

    async fn query_race(&self, filters: Vec<Filter>) -> Vec<Event> {
        let label = query_label("race", &filters);
        let Ok(events) = self.hub.timed(label, self.hub.pool.query_race(&self.urls, filters, QUERY_TIMEOUT)).await else { return vec![] };
        newest_first(events)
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
        Subscription::new(rx, HubReq { hub: self.hub.clone(), sub_id, urls: self.urls.clone() })
    }

    fn register_auth_keys(&self, keys: Vec<Keys>) {
        self.hub.pool.register_auth_keys(&self.urls, keys);
    }
}

struct HubReq {
    hub: Arc<Hub>,
    sub_id: String,
    urls: Vec<String>,
}

impl StandingReq for HubReq {
    fn replace(&self, filters: Vec<Filter>) {
        self.hub.pool.subscribe(&self.sub_id, &self.urls, filters);
    }
}

impl Drop for HubReq {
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
    subs: Vec<MemorySub>,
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
    /// How many more settled and whole reads are cut short.
    cuts: usize,
}

/// A standing subscription, which gets each event once, as relay-pool's do.
struct MemorySub {
    id: u64,
    filters: Vec<Filter>,
    tx: mpsc::UnboundedSender<Event>,
    seen: std::collections::HashSet<EventId>,
}

impl MemorySub {
    fn send(&mut self, event: &Event) {
        if self.seen.insert(event.id) {
            let _ = self.tx.send(event.clone());
        }
    }
}

impl MemoryState {
    fn cut_short(&mut self) -> bool {
        let is_cut = self.cuts > 0;
        self.cuts -= usize::from(is_cut);
        is_cut
    }

    /// The stored events that `filters` match, newest first and, under a cap, only the
    /// newest of each filter's.
    fn stored(&self, filters: &[Filter]) -> Vec<Event> {
        let mut out: Vec<Event> = Vec::new();
        for f in filters {
            let mut matched: Vec<&Event> = self.events.iter().filter(|e| self.serves(e) && f.match_event(e, MatchEventOptions::default())).collect();
            matched.sort_by_key(|e| std::cmp::Reverse(e.created_at));
            matched.truncate(f.limit.unwrap_or(usize::MAX).min(self.max_results.unwrap_or(usize::MAX)));
            for e in matched {
                if !out.iter().any(|o| o.id == e.id) {
                    out.push(e.clone());
                }
            }
        }
        newest_first(out)
    }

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
struct MemoryReq {
    state: Weak<Mutex<MemoryState>>,
    id: u64,
}

impl StandingReq for MemoryReq {
    fn replace(&self, filters: Vec<Filter>) {
        let Some(state) = self.state.upgrade() else { return };
        let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
        let stored = st.stored(&filters);
        if let Some(sub) = st.subs.iter_mut().find(|sub| sub.id == self.id) {
            sub.filters = filters;
            stored.iter().for_each(|event| sub.send(event));
        }
    }
}

/// One the relay refused.
impl StandingReq for () {
    fn replace(&self, _filters: Vec<Filter>) {}
}

impl Drop for MemoryReq {
    fn drop(&mut self) {
        if let Some(state) = self.state.upgrade() {
            state.lock().unwrap_or_else(|e| e.into_inner()).subs.retain(|sub| sub.id != self.id);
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

    /// Cut the next `n` settled or whole reads short: one is answered by no relay, the
    /// other by none to the end.
    pub fn cut_short(&self, n: usize) {
        self.inner.lock().unwrap().cuts = n;
    }

    /// Subscriptions refused for the cap so far.
    pub fn refused_subscriptions(&self) -> usize {
        self.inner.lock().unwrap().refused_subs
    }

    /// Standing subscriptions currently open.
    pub fn open_subscriptions(&self) -> usize {
        let mut st = self.inner.lock().unwrap();
        st.subs.retain(|sub| !sub.tx.is_closed());
        st.subs.len()
    }

    /// What each standing subscription open now asks for.
    pub fn asked(&self) -> Vec<Vec<Filter>> {
        self.inner.lock().unwrap().subs.iter().map(|sub| sub.filters.clone()).collect()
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
        st.subs.retain(|sub| !sub.tx.is_closed());
        let served = st.serves(&event);
        for sub in &mut st.subs {
            if served && sub.filters.iter().any(|f| f.match_event(&event, MatchEventOptions::default())) {
                sub.send(&event);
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
        Ok(st.stored(&filters))
    }

    async fn query_settled(&self, filters: Vec<Filter>) -> anyhow::Result<Read> {
        let events = self.query(filters).await?;
        let whole = !self.inner.lock().unwrap().cut_short();
        Ok(Read { events: if whole { events } else { vec![] }, whole })
    }

    /// Paged reads aren't told apart: what the pages of one come to is all there is, or
    /// for one cut short the newest half of that.
    async fn query_all(&self, filter: Filter) -> anyhow::Result<Read> {
        let mut st = self.inner.lock().unwrap();
        st.queries += 1;
        let cap = st.max_results.take();
        let mut events = st.stored(&[filter]);
        st.max_results = cap;
        let whole = !st.cut_short();
        if !whole {
            events.truncate(events.len() / 2);
        }
        Ok(Read { events, whole })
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
        st.subs.retain(|sub| !sub.tx.is_closed());
        if st.max_subs.is_some_and(|max| st.subs.len() >= max) {
            st.refused_subs += 1;
            return Subscription::new(rx, ());
        }
        // Stored events first, as a relay replays them before EOSE.
        let stored = st.stored(&filters);
        let id = st.next_sub;
        st.next_sub += 1;
        let mut sub = MemorySub { id, filters, tx, seen: Default::default() };
        stored.iter().for_each(|event| sub.send(event));
        st.subs.push(sub);
        Subscription::new(rx, MemoryReq { state: Arc::downgrade(&self.inner), id })
    }

    fn register_auth_keys(&self, keys: Vec<Keys>) {
        self.inner.lock().unwrap().authed.extend(keys.iter().map(|k| k.public_key()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A relay can have each read of all it holds take as long as one may.
    #[tokio::test(start_paused = true)]
    async fn a_long_read_does_not_keep_others_waiting_for_its_slot() {
        let hub = Hub::with_query_limit(Keys::generate(), 1);
        let started = tokio::time::Instant::now();
        let long = hub.timed("long".into(), tokio::time::sleep(READ_TIMEOUT));
        let quick = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            hub.timed("quick".into(), async {}).await.unwrap();
            started.elapsed()
        };
        let (_, waited) = tokio::join!(long, quick);
        assert!((QUERY_TIMEOUT..QUERY_TIMEOUT * 2).contains(&waited), "{waited:?}");
        assert_eq!(hub.queries.available_permits(), 1);
    }
}
