//! BridgeManager: the portal's data plane. Owns one Discord gateway (one bot
//! application serves every bridge) and, per bridge, a headless Concord client.
//! Drives the lifecycle: draft -> pending_confirm (in-channel code) -> active
//! (routing attached) -> paused/severed/unlinked.
//!
//! The in-channel confirm is the Armada side's consent gate: only a member
//! holding MANAGE_CHANNELS (or the owner) can flip a bridge live, and the
//! portal cannot bypass it.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, RwLock, Weak};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use async_trait::async_trait;
use bridge::client::{BotCommand, BotCommandArg, ConcordClient, OpenedChat, SendChat, TaskGuard, now_ms, resolve_invite};
use bridge::community::{Attachment, CommunityRuntime};
use bridge::discord::{CommandMessage, DiscordAdapter, DiscordEvents, TypingEvent};
use bridge::key_intake::{intake_access_keys, intake_direct_invite_keys};
use bridge::profiles::Kind0ProfileResolver;
use bridge::puppets::PuppetCache;
use bridge::relays::{Hub, RelayLike, Relays};
use bridge::router::{BridgeRouter, RouterOptions, SelfIds, WebhookMessage, is_missing_permissions};
use bridge::store::{MappingStore, PgMappingStore};
use bridge::transform::parse_bot_command;
use bridge::types::{ChannelLink, DiscordInboundMessage, DiscordMessageDelete, DiscordReaction};
use concord::community::{ChannelView, Membership, RootVerdict};
use concord::guestbook::MemberState;
use concord::invite::{InviteError, invite_delivery_relays, parse_invite_link, stock_relays};
use concord::roles::perm;
use deadpool_postgres::Pool;
use nostr::prelude::{Keys, SecretKey};
use rand::RngCore;
use regex::Regex;
use serde_json::{Value, json};
use tokio::task::JoinHandle;

use crate::catchup::{CatchUpIo, catch_up_needed, replay_discord_since};
use crate::discord_rest::{DiscordRest, RestMessage, rest_to_inbound};
use crate::env::PortalEnv;
use crate::relay_guard::filter_public_relays;
use crate::seal::{seal, unseal};

mod bridged_role;
mod history_jobs;
mod identity;
mod kicked;

/// Every column a bridge row is read with. `bridge_id` is read as text and
/// compared as `($1::text)::uuid`, so no uuid type crosses the driver.
pub const BRIDGE_COLUMNS: &str = "bridge_id::text AS bridge_id, owner_discord_id, status, status_detail, invite_url_sealed, \
     master_secret_sealed, primary_sk_sealed, primary_pk, community_id, community_name, discord_guild_id, \
     discord_channel_id, concord_channel_id, confirm_code, options, link_group::text AS link_group, history, membership_sealed";

#[derive(Clone, Debug, Default)]
pub struct BridgeRow {
    pub bridge_id: String,
    pub owner_discord_id: String,
    pub status: String,
    pub status_detail: Option<String>,
    pub invite_url_sealed: Option<Vec<u8>>,
    pub master_secret_sealed: Option<Vec<u8>>,
    pub primary_sk_sealed: Option<Vec<u8>>,
    pub primary_pk: Option<String>,
    pub community_id: Option<String>,
    pub community_name: Option<String>,
    pub discord_guild_id: Option<String>,
    pub discord_channel_id: Option<String>,
    pub concord_channel_id: Option<String>,
    pub confirm_code: Option<String>,
    pub options: Value,
    /// Bridges linked in one request share a group and its confirm code.
    pub link_group: Option<String>,
    /// History requested for this bridge, and its progress (migration 019).
    pub history: Value,
    /// The community keys it last started with, sealed (migration 023): what it starts
    /// from when its invite link can no longer be read.
    pub membership_sealed: Option<Vec<u8>>,
}

impl BridgeRow {
    pub fn from_row(r: &tokio_postgres::Row) -> BridgeRow {
        BridgeRow {
            bridge_id: r.get("bridge_id"),
            owner_discord_id: r.get("owner_discord_id"),
            status: r.get("status"),
            status_detail: r.get("status_detail"),
            invite_url_sealed: r.get("invite_url_sealed"),
            master_secret_sealed: r.get("master_secret_sealed"),
            primary_sk_sealed: r.get("primary_sk_sealed"),
            primary_pk: r.get("primary_pk"),
            community_id: r.get("community_id"),
            community_name: r.get("community_name"),
            discord_guild_id: r.get("discord_guild_id"),
            discord_channel_id: r.get("discord_channel_id"),
            concord_channel_id: r.get("concord_channel_id"),
            confirm_code: r.get("confirm_code"),
            options: r.get("options"),
            link_group: r.get("link_group"),
            history: r.get("history"),
            membership_sealed: r.get("membership_sealed"),
        }
    }
}

pub async fn bridge_by_id(pool: &Pool, bridge_id: &str) -> anyhow::Result<Option<BridgeRow>> {
    let sql = format!("SELECT {BRIDGE_COLUMNS} FROM bridges WHERE bridge_id = ($1::text)::uuid");
    Ok(pool.get().await?.query_opt(&sql, &[&bridge_id]).await?.as_ref().map(BridgeRow::from_row))
}

/// Whether a bridge of this `status` is to run.
fn runs(status: &str) -> bool {
    matches!(status, "active" | "pending_confirm")
}

pub static CONFIRM_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^/bridge confirm ([0-9a-f]{8})$").unwrap());

/// How long a bridge may keep failing to start before the failure is committed
/// as a sever. Relays give no tombstones: an empty query for the invite bundle
/// can mean the community was dissolved, or that no relay happened to answer
/// inside one boot's window — the two are indistinguishable from a single
/// attempt. Only failure sustained across retries this long is treated as the
/// community actually being gone.
pub const START_FAILURE_SEVER_AFTER: &str = "7 days";
const START_RETRY_BASE: Duration = Duration::from_secs(5 * 60);
const START_RETRY_MAX: Duration = Duration::from_secs(6 * 60 * 60);

/// Backoff for reconnecting the shared gateway after its login fails. Short,
/// because the gateway being down blocks every active bridge at once.
const GATEWAY_RETRY_BASE: Duration = Duration::from_secs(10);
const GATEWAY_RETRY_MAX: Duration = Duration::from_secs(10 * 60);

/// How many bridges may be starting at once during boot; see `start_all`.
const START_CONCURRENCY: usize = 12;

/// How many catch-ups run at once. Two thirds of the shared hub's query slots: live
/// folds and retried starts still need the rest.
const CATCH_UP_CONCURRENCY: usize = 8;

/// How often, and how soon, a bridge asks again for what was said while it was down when
/// nobody answered.
const CATCH_UP_RETRIES: u32 = 8;
const CATCH_UP_RETRY_BASE: Duration = Duration::from_secs(30);
const CATCH_UP_RETRY_MAX: Duration = Duration::from_secs(60 * 60);

/// Most Discord messages one start-time catch-up reads per channel. Bounds an
/// old anchor — a bridge down for weeks — to a burst the channel can absorb.
const DISCORD_CATCHUP_MAX: usize = 500;

/// Deadlines for each stage of a bridge start. Every relay call carries its own
/// timeout, but not everything a start awaits does, and one start that never
/// returns holds a boot worker for good: with START_CONCURRENCY of them stuck,
/// every bridge still queued stays dark (2026-10-16, 20 bridges). A stage that
/// overruns is a start failure like any other — retried with backoff, never a
/// sever on its own — and its error names the stage.
const STAGE_RELAY: Duration = Duration::from_secs(90);
const STAGE_DNS: Duration = Duration::from_secs(30);
const STAGE_DB: Duration = Duration::from_secs(30);
const STAGE_NAMES: Duration = Duration::from_secs(15);
/// Backstop over a whole start, past the sum of its stages.
const START_DEADLINE: Duration = Duration::from_secs(10 * 60);

/// How long a boot waits for the gateway to describe every server before
/// starting bridges anyway; what is missing falls back to REST.
const DIRECTORY_WAIT: Duration = Duration::from_secs(30);

/// Where a boot's Discord facts came from: the gateway's directory, or REST.
/// Reported and reset with each `start_all`, so a boot's REST cost is visible.
#[derive(Default)]
struct DiscordCalls {
    /// Bridges paused because the bot is no longer in their server.
    removed: AtomicUsize,
    names_known: AtomicUsize,
    names_fetched: AtomicUsize,
    catch_ups_skipped: AtomicUsize,
    catch_ups_fetched: AtomicUsize,
}

impl DiscordCalls {
    fn take(&self) -> String {
        let n = |a: &AtomicUsize| a.swap(0, Ordering::Relaxed);
        format!(
            "{} paused (bot removed from their server); names: {} from the gateway, {} via REST; Discord catch-up: {} skipped, {} fetched",
            n(&self.removed),
            n(&self.names_known),
            n(&self.names_fetched),
            n(&self.catch_ups_skipped),
            n(&self.catch_ups_fetched)
        )
    }
}

/// How long a community that failed to open fails its bridges' starts without
/// trying again. Its bridges are queued together at boot, and each one
/// re-running a fold that just timed out would hold a boot worker for the
/// whole relay deadline, one bridge after another.
const COMMUNITY_REOPEN_AFTER: Duration = Duration::from_secs(60);

/// Wall time spent in each start stage since the last boot summary: what a
/// slow boot is spending its time on, without rehearsing one beside it.
static STAGE_TIMES: Mutex<Vec<(&'static str, u32, Duration)>> = Mutex::new(Vec::new());

async fn stage<T>(name: &'static str, limit: Duration, fut: impl std::future::Future<Output = anyhow::Result<T>>) -> anyhow::Result<T> {
    let began = Instant::now();
    let result = tokio::time::timeout(limit, fut).await;
    let took = began.elapsed();
    {
        let mut times = lock(&STAGE_TIMES);
        match times.iter_mut().find(|(n, _, _)| *n == name) {
            Some(row) => {
                row.1 += 1;
                row.2 += took;
            }
            None => times.push((name, 1, took)),
        }
    }
    match result {
        Ok(result) => result,
        Err(_) => bail!("{name} timed out after {}s", limit.as_secs()),
    }
}

/// Raised when an active bridge is asked to start while the shared Discord
/// gateway is down. Deliberately its OWN error, not a start failure: the
/// gateway being unreachable is process-wide and transient and says NOTHING
/// about the community, so it must never advance the seven-day sever streak.
/// Treating it as a start failure once severed every active bridge on a boot
/// that raced a Discord API blip (2026-08-27, ~378 bridges).
#[derive(Debug, thiserror::Error)]
#[error("Discord gateway not connected; deferring bridge start")]
pub struct GatewayUnavailable;

/// Raised when a bridge's Discord server is one the bot is no longer in. Not a
/// start failure: nothing about the community is wrong, and retrying cannot
/// help until someone re-adds the bot. The bridge is paused instead, marked so
/// that re-adding the bot resumes it (see `pause_bot_removed`).
#[derive(Debug, thiserror::Error)]
#[error("the bot was removed from this Discord server")]
pub struct BotRemoved;

/// A Refounding left this bridge's identity out of the community: it holds
/// only planes everyone else has left, so it is paused, not retried.
#[derive(Debug, thiserror::Error)]
#[error("a Refounding removed this bridge from its Armada community")]
pub struct RefoundedOut;

/// The community's fold doesn't have a bridge's channel, or it is private and the
/// bridge's bot was handed no key to it.
#[derive(Debug, thiserror::Error)]
#[error("concord channel not found (deleted, or key not held)")]
pub struct ChannelNotFound;

const REFOUNDED_OUT_DETAIL: &str =
    "A Refounding in the Armada community left this bridge out (a moderator removed it). Re-invite the bridge in Armada, then resume it.";

/// A moderator kicked this bridge's identity from its Armada community. A
/// Kick isn't a ban: the bridge may join again, but only when its operator
/// resumes it, since joining on its own would undo the Kick at every start.
#[derive(Debug, thiserror::Error)]
#[error("an Armada moderator removed this bridge from its community")]
pub struct KickedOut;

const KICKED: &str = "kicked";
const KICKED_DETAIL: &str = "An Armada moderator removed this bridge from the community. Resume it to have it join again, with every channel it was mirroring.";
/// `options` key set by a resume of a bridge paused for a Kick: its next start joins again.
const REJOIN: &str = "rejoin";

/// `options` keys marking a pause the portal made, not a person. Only such a
/// pause is ever lifted automatically; any other stop clears them.
const PAUSED_FOR: &str = "pausedFor";
const RESUME_TO: &str = "resumeTo";
const BOT_REMOVED: &str = "bot-removed";
const BOT_REMOVED_DETAIL: &str = "The bot was removed from this Discord server. Add it back and the bridge resumes on its own.";

/// The kind-10304 command manifest every bridge primary advertises.
pub fn bridge_commands() -> Vec<BotCommand> {
    vec![
        BotCommand {
            name: "bridge",
            description: "Manage this channel's Discord bridge. /bridge confirm <code> approves a pending link; /bridge role <name> chooses the Role Discord members are given; /bridge unlink stops mirroring this channel.",
            args: vec![
                BotCommandArg { name: "action", kind: "choice", description: "What to do", required: true, choices: Some(vec!["confirm", "role", "unlink"]) },
                BotCommandArg {
                    name: "code",
                    kind: "string",
                    description: "The 8-character confirm code, or the Role Discord members are given (off for none)",
                    required: false,
                    choices: None,
                },
            ],
        },
        BotCommand { name: "help", description: "What this bridge bot does and which commands it answers.", args: vec![] },
    ]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LiveStatus {
    PendingConfirm,
    Active,
}

/// A community's shared runtime, and the connections it runs on.
struct Community {
    runtime: Arc<CommunityRuntime>,
    relays: Relays,
}

/// Where a community is, or was, opened. Bridges of one community start
/// concurrently at boot; the lock makes the first open it and the rest wait.
#[derive(Default)]
struct CommunitySlot {
    live: Weak<Community>,
    failed: Option<(Instant, String)>,
}

/// Which bridges can share a runtime: those whose memberships agree on
/// everything the control fold and the connections depend on. Holds the root,
/// so it lives only in memory and is never logged.
fn community_key(m: &Membership) -> String {
    let mut relays = m.relays.clone();
    relays.sort();
    format!("{}|{}|{}|{}|{}", m.community_id, m.root_epoch, m.root, m.control_pk.as_deref().unwrap_or(""), relays.join(" "))
}

struct Running {
    id: String,
    client: Arc<ConcordClient>,
    community: Arc<Community>,
    link: ChannelLink,
    confirm_code: String,
    /// The channel as first started; the attachment tracks rekeys after that.
    channel: Mutex<ChannelView>,
    status: Mutex<LiveStatus>,
    router: RwLock<Option<Arc<BridgeRouter>>>,
    attachment: Mutex<Option<Attachment>>,
    /// Follows a private channel's rotations and deliveries while running.
    key_watch: Mutex<Option<TaskGuard>>,
    /// Judges again what Armada held, as what it's judged by moves.
    rejudge: Mutex<Option<TaskGuard>>,
    /// When it started, ms: a command dated before was another bridge's.
    started_ms: u64,
}

impl Running {
    fn router(&self) -> Option<Arc<BridgeRouter>> {
        self.router.read().unwrap_or_else(|e| e.into_inner()).clone()
    }
    fn status(&self) -> LiveStatus {
        *self.status.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn channel(&self) -> ChannelView {
        let current = self.attachment.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(Attachment::channel);
        current.unwrap_or_else(|| self.channel.lock().unwrap_or_else(|e| e.into_inner()).clone())
    }
    fn primary(&self) -> &Keys {
        self.client.primary()
    }
    /// Stop receiving chat, and mirroring what came. The community's runtime,
    /// connections and subscriptions go with its last bridge.
    fn halt(&self) {
        self.attachment.lock().unwrap_or_else(|e| e.into_inner()).take();
        self.key_watch.lock().unwrap_or_else(|e| e.into_inner()).take();
        self.rejudge.lock().unwrap_or_else(|e| e.into_inner()).take();
        // Gone before it stops: a catch-up that still finds it was turned away by nothing.
        let router = self.router.write().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(router) = router {
            router.stop();
        }
    }
}

/// Full-jitter backoff: bridges share relays, so one relay outage puts many of
/// them in the retry path at once, and identical delays would line them up on
/// the same tick against a host that is already struggling.
fn jittered(base: Duration, max: Duration, attempt: u32) -> Duration {
    let cap = (base * 2u32.pow(attempt.min(6))).min(max);
    let half = cap / 2;
    half + half.mul_f64(rand::random::<f64>())
}

pub struct BridgeManager {
    me: Weak<BridgeManager>,
    pool: Pool,
    env: PortalEnv,
    rest: DiscordRest,
    /// One shared store: mapping rows for every router, plus catch-up cursors.
    store: Arc<PgMappingStore>,
    communities: Mutex<HashMap<String, Arc<tokio::sync::Mutex<CommunitySlot>>>>,
    /// Resolves the invites of starting bridges. One hub, not one per start:
    /// that was a burst of fresh connections per bridge at every boot, and
    /// relays that limit connection rate answer a burst with 429s. Connections
    /// close on their own once idle.
    bootstrap: Arc<Hub>,
    /// Every community's connections: one per relay for the process, whose
    /// subscriptions relay-pool merges into a few REQs (see bridge::relays
    /// for the three layouts that failed first).
    communities_hub: Arc<Hub>,
    adapter: RwLock<Option<Arc<DiscordAdapter>>>,
    running: Mutex<HashMap<String, Arc<Running>>>,
    by_discord_channel: Mutex<HashMap<String, String>>,
    /// Pending start-retry timers by bridge id; cancelled by `stop`.
    start_retries: Mutex<HashMap<String, JoinHandle<()>>>,
    /// Held by each bridge's start while it runs. Two at once would each mirror what
    /// the bridge missed, so the other waits, and finds it live.
    starts: Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>,
    /// Set once boot's `start_all` has run, so a LATE gateway connect knows to
    /// bring deferred bridges up rather than double-start them.
    booted: AtomicBool,
    discord_calls: DiscordCalls,
    /// Bridges with a history copy running in this process.
    history_running: Mutex<std::collections::HashSet<String>>,
    /// Boots in progress, and the catch-ups their starts deferred.
    catch_ups: Mutex<(usize, Vec<Started>)>,
    /// Held by each catch-up while it runs.
    catch_up_turns: tokio::sync::Semaphore,
    /// Bots whose profile, inbox list and commands went out this run.
    announced: Mutex<std::collections::HashSet<String>>,
    /// Held while a link takes its pairing's bot and while an unlink lets one
    /// go, so a link is never handed a bot that is leaving.
    identities: tokio::sync::Mutex<()>,
    /// Gives puppets the bridged Role (`/bridge role`) for every router.
    admitter: Arc<bridged_role::RoleAdmitter>,
}

/// A bridge that has started, and may have missed something.
struct Started {
    bridge: Arc<Running>,
    /// When its live routing attached.
    live_from_ms: u64,
    /// From when on its Armada channel is still to be read, if it was read before.
    unread_from: Option<u64>,
}

/// Where a bridge may have missed something.
#[derive(Clone, Copy, Debug)]
enum Side {
    Armada,
    Discord,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl BridgeManager {
    pub fn new(pool: Pool, env: PortalEnv) -> Arc<BridgeManager> {
        Arc::new_cyclic(|me| BridgeManager {
            me: me.clone(),
            store: Arc::new(PgMappingStore::new(pool.clone())),
            pool,
            env,
            rest: DiscordRest::new(),
            communities: Mutex::default(),
            bootstrap: Hub::new(Keys::generate()),
            communities_hub: Hub::with_query_limit(Keys::generate(), bridge::relays::SHARED_HUB_QUERY_CONCURRENCY),
            adapter: RwLock::new(None),
            running: Mutex::default(),
            by_discord_channel: Mutex::default(),
            start_retries: Mutex::default(),
            starts: Mutex::default(),
            booted: AtomicBool::new(false),
            discord_calls: DiscordCalls::default(),
            history_running: Mutex::default(),
            catch_ups: Mutex::default(),
            catch_up_turns: tokio::sync::Semaphore::new(CATCH_UP_CONCURRENCY),
            announced: Mutex::default(),
            identities: tokio::sync::Mutex::default(),
            admitter: Arc::new(bridged_role::RoleAdmitter::new(me.clone())),
        })
    }

    fn arc(&self) -> Arc<BridgeManager> {
        self.me.upgrade().expect("the manager outlives its own calls")
    }

    fn adapter(&self) -> Option<Arc<DiscordAdapter>> {
        self.adapter.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn store(&self) -> &Arc<PgMappingStore> {
        &self.store
    }

    /// Communities with a live runtime (operational visibility).
    pub fn communities(&self) -> usize {
        lock(&self.communities).values().filter(|s| s.try_lock().is_ok_and(|s| s.live.strong_count() > 0)).count()
    }

    /// Relay counters summed over every connection set in use, with how many
    /// sockets are open to each relay.
    pub fn relay_stats(&self) -> std::collections::BTreeMap<String, (usize, relay_pool::RelayStats)> {
        let mut hubs: Vec<Arc<Hub>> = vec![self.bootstrap.clone()];
        for slot in lock(&self.communities).values() {
            if let Ok(slot) = slot.try_lock()
                && let Some(community) = slot.live.upgrade()
                && !hubs.iter().any(|h| Arc::ptr_eq(h, community.relays.hub()))
            {
                hubs.push(community.relays.hub().clone());
            }
        }
        let mut out: std::collections::BTreeMap<String, (usize, relay_pool::RelayStats)> = Default::default();
        for (url, s) in hubs.iter().flat_map(|h| h.stats()) {
            let (sockets, t) = out.entry(url).or_default();
            *sockets += usize::from(s.connected);
            t.connected |= s.connected;
            t.connects += s.connects;
            t.connect_failures += s.connect_failures;
            t.refused += s.refused;
            t.closed += s.closed;
            t.auth_rejected += s.auth_rejected;
            t.reqs += s.reqs;
            t.answered += s.answered;
            t.answer_ms += s.answer_ms;
            t.unanswered += s.unanswered;
            t.never_sent += s.never_sent;
        }
        out
    }

    pub async fn init(&self) -> anyhow::Result<()> {
        if self.env.discord_bot_token.is_empty() {
            tracing::warn!("DISCORD_TOKEN not set; bridges cannot go live");
        } else {
            self.connect_adapter(0).await;
        }
        if let Some(adapter) = self.adapter() {
            // The bot may have been re-added while the portal was down.
            for guild in self.bot_removed_guilds().await? {
                if adapter.in_guild(&guild) == Some(true) {
                    self.resume_bot_removed(&guild).await?;
                }
            }
        }
        self.start_all(self.bridges_to_start().await?).await;
        self.booted.store(true, Ordering::SeqCst);
        Ok(())
    }

    /// Every bridge that should be running, most recently active first.
    ///
    /// Boot is a queue, and whatever sits at the back stays dark until the front
    /// has started; in heap order that was arbitrary, so a busy channel could
    /// wait out the whole boot behind hundreds that never speak. Ordering by the
    /// newest mirrored message puts the conversations people are having first.
    async fn bridges_to_start(&self) -> anyhow::Result<Vec<BridgeRow>> {
        let sql = format!(
            "SELECT {BRIDGE_COLUMNS} FROM bridges b
             LEFT JOIN LATERAL (
               SELECT m.created_at FROM messages m
               WHERE m.tenant_id = 'default' AND m.discord_channel_id = b.discord_channel_id
               ORDER BY m.created_at DESC LIMIT 1
             ) last ON true
             WHERE b.status IN ('pending_confirm', 'active')
             ORDER BY last.created_at DESC NULLS LAST"
        );
        Ok(self.pool.get().await?.query(&sql, &[]).await?.iter().map(BridgeRow::from_row).collect())
    }

    /// Bring up the shared Discord gateway, retrying with capped backoff.
    ///
    /// A failed login (the REST preflight refused during a network blip,
    /// 2026-08-27) used to leave the gateway down for the whole process
    /// lifetime, which turned that blip into a mass sever. Now the gateway heals
    /// on its own and deferred bridges come up when it does. A persistent error
    /// (bad token, MESSAGE_CONTENT not enabled) just keeps logging.
    fn connect_adapter(&self, attempt: u32) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            let events = Arc::new(ManagerEvents(self.me.clone()));
            match DiscordAdapter::connect(&self.env.discord_bot_token, events).await {
                Ok(adapter) => {
                    tracing::info!("discord gateway up");
                    // Before any bridge starts, so their names and catch-up
                    // checks read the directory rather than REST.
                    adapter.wait_for_directory(DIRECTORY_WAIT).await;
                    *self.adapter.write().unwrap_or_else(|e| e.into_inner()) = Some(adapter);
                    if self.booted.load(Ordering::SeqCst) {
                        let me = self.arc();
                        tokio::spawn(async move { me.on_adapter_connected().await });
                    }
                }
                Err(error) => {
                    let delay = jittered(GATEWAY_RETRY_BASE, GATEWAY_RETRY_MAX, attempt);
                    tracing::error!(attempt = attempt + 1, retry_in_s = delay.as_secs(), error = %format!("{error:#}"), "discord gateway failed to start");
                    let me = self.arc();
                    tokio::spawn(async move {
                        tokio::time::sleep(delay).await;
                        me.connect_adapter(attempt + 1).await;
                    });
                }
            }
        })
    }

    /// The gateway came up AFTER boot. Bridges that deferred while it was down
    /// are sitting on a backoff timer; start them now.
    async fn on_adapter_connected(&self) {
        let Ok(rows) = self.bridges_to_start().await else { return };
        let deferred: Vec<BridgeRow> = rows.into_iter().filter(|r| !self.is_live(&r.bridge_id)).collect();
        for row in &deferred {
            self.cancel_start_retry(&row.bridge_id);
        }
        if !deferred.is_empty() {
            tracing::info!(count = deferred.len(), "gateway back; starting deferred bridges");
            self.start_all(deferred).await;
        }
    }

    /// Replay what a bridge missed while down, on both sides. What can't be read is tried
    /// again while the bridge runs, and else its next start goes on from the same place.
    async fn catch_up(&self, started: &Started) {
        for side in [Side::Armada, Side::Discord] {
            if let Err(error) = self.catch_up_on(started, side).await {
                tracing::warn!(bridge = %started.bridge.id, ?side, error = %format!("{error:#}"), "catch-up failed; trying again later");
                self.retry_catch_up(started, side);
            }
        }
    }

    /// A few at a time: unbounded, they would fill the shared hub's query slots, and starve
    /// the live folds and retried starts that share them.
    async fn catch_up_on(&self, &Started { ref bridge, live_from_ms, unread_from }: &Started, side: Side) -> anyhow::Result<()> {
        let _turn = self.catch_up_turns.acquire().await?;
        match side {
            Side::Armada => self.backfill_missed(bridge, live_from_ms, unread_from).await,
            Side::Discord => self.catch_up_discord(bridge, live_from_ms).await,
        }
    }

    fn retry_catch_up(&self, &Started { ref bridge, live_from_ms, unread_from }: &Started, side: Side) {
        let (me, bridge) = (self.me.clone(), Arc::downgrade(bridge));
        tokio::spawn(async move {
            for attempt in 0..CATCH_UP_RETRIES {
                tokio::time::sleep(jittered(CATCH_UP_RETRY_BASE, CATCH_UP_RETRY_MAX, attempt)).await;
                let (Some(me), Some(bridge)) = (me.upgrade(), bridge.upgrade()) else { return };
                if bridge.router().is_none() {
                    return;
                }
                let started = Started { bridge, live_from_ms, unread_from };
                match me.catch_up_on(&started, side).await {
                    Ok(()) => return,
                    Err(error) => tracing::warn!(bridge = %started.bridge.id, ?side, attempt, error = %format!("{error:#}"), "catch-up failed again"),
                }
            }
        });
    }

    /// Run the catch-ups a boot deferred, the busiest bridges' first.
    fn run_deferred_catch_ups(&self, deferred: Vec<Started>) {
        if deferred.is_empty() {
            return;
        }
        let me = self.arc();
        tokio::spawn(async move {
            let began = Instant::now();
            let total = deferred.len();
            let queue = Arc::new(Mutex::new(std::collections::VecDeque::from(deferred)));
            let workers = (0..CATCH_UP_CONCURRENCY.min(total)).map(|_| {
                let (me, queue) = (me.clone(), queue.clone());
                async move {
                    loop {
                        let next = lock(&queue).pop_front();
                        let Some(started) = next else { break };
                        // Stopped since: one started again in its place has its own.
                        if started.bridge.router().is_none() {
                            continue;
                        }
                        // In a task of its own, or one that panics would end all the others.
                        let (me, id) = (me.clone(), started.bridge.id.clone());
                        if let Err(error) = tokio::spawn(async move { me.catch_up(&started).await }).await {
                            tracing::error!(bridge = %id, %error, "a catch-up ended early");
                        }
                    }
                }
            });
            futures_util::future::join_all(workers).await;
            tracing::info!("{total} deferred catch-ups ran in {}s", began.elapsed().as_secs());
        });
    }

    /// Bring every stored bridge up, several at a time.
    ///
    /// One at a time took half an hour for a few hundred bridges, and a single
    /// unresponsive relay made the wait unbounded for everything after it.
    /// Bounded rather than unbounded: bridges share relays and one bot token, so
    /// starting all at once would aim hundreds of simultaneous REQs at the same
    /// few hosts and spend the token's REST budget on name lookups.
    async fn start_all(&self, rows: Vec<BridgeRow>) {
        lock(&self.catch_ups).0 += 1;
        let began = Instant::now();
        let total = rows.len();
        let ids: Vec<String> = rows.iter().map(|r| r.bridge_id.clone()).collect();
        let queue = Arc::new(Mutex::new(std::collections::VecDeque::from(rows)));
        let workers = (0..START_CONCURRENCY.min(total)).map(|_| {
            let queue = queue.clone();
            async move {
                loop {
                    let next = lock(&queue).pop_front();
                    let Some(row) = next else { break };
                    // In a task of its own, or one that panics would end the boot.
                    let (me, id) = (self.arc(), row.bridge_id.clone());
                    if let Err(error) = tokio::spawn(async move { me.start_tracked(row, 0).await }).await {
                        tracing::error!(bridge = %id, %error, "a start ended early");
                    }
                }
            }
        });
        futures_util::future::join_all(workers).await;
        let live = ids.iter().filter(|id| self.is_live(id)).count();
        tracing::info!("{live}/{total} bridges live in {}s; {}; stages: {}", began.elapsed().as_secs(), self.discord_calls.take(), self.take_stage_times());
        // Which queries held the hubs' slots, and how long others waited for one.
        tracing::info!("boot queries, communities hub: {}", self.communities_hub.take_query_report());
        tracing::info!("boot queries, bootstrap hub: {}", self.bootstrap.take_query_report());
        let deferred = {
            let mut c = lock(&self.catch_ups);
            c.0 -= 1;
            if c.0 == 0 { std::mem::take(&mut c.1) } else { Vec::new() }
        };
        self.run_deferred_catch_ups(deferred);
    }

    /// Where the starts' time went since the last summary, slowest stage first.
    fn take_stage_times(&self) -> String {
        let mut t = std::mem::take(&mut *lock(&STAGE_TIMES));
        t.sort_by_key(|(_, _, d)| std::cmp::Reverse(*d));
        t.iter().map(|(n, c, d)| format!("{n} {c}x {:.0}s", d.as_secs_f64())).collect::<Vec<_>>().join(", ")
    }

    fn active_router_for(&self, discord_channel_id: &str) -> Option<(Arc<Running>, Arc<BridgeRouter>)> {
        let id = lock(&self.by_discord_channel).get(discord_channel_id).cloned()?;
        let rb = lock(&self.running).get(&id).cloned()?;
        if rb.status() != LiveStatus::Active {
            return None;
        }
        let router = rb.router()?;
        Some((rb, router))
    }

    pub fn live_count(&self) -> usize {
        lock(&self.running).len()
    }

    pub fn is_live(&self, bridge_id: &str) -> bool {
        lock(&self.running).contains_key(bridge_id)
    }

    /// The router of a bridge as it runs now: one paused and resumed has another.
    fn routing(&self, bridge_id: &str) -> Option<Arc<BridgeRouter>> {
        lock(&self.running).get(bridge_id)?.router()
    }

    /// The live router and link for a Discord channel (history backfill hook).
    pub fn router_for(&self, discord_channel_id: &str) -> Option<(Arc<BridgeRouter>, ChannelLink)> {
        self.active_router_for(discord_channel_id).map(|(rb, router)| (router, rb.link.clone()))
    }

    /// Re-fold the control plane for the live bridge on a Discord channel, so a
    /// just-imported channel is known before the backfill publishes into it.
    pub async fn resync_for(&self, discord_channel_id: &str) -> anyhow::Result<()> {
        if let Some((rb, _)) = self.active_router_for(discord_channel_id) {
            rb.client.sync_control().await?;
        }
        Ok(())
    }

    /// Whether the live bridge's fold knows this Concord channel.
    pub fn channel_known(&self, discord_channel_id: &str, concord_channel_id_hex: &str) -> bool {
        self.active_router_for(discord_channel_id).is_some_and(|(rb, _)| rb.client.channel(concord_channel_id_hex).is_some())
    }
}

/// What the wizard's pairing step shows for a pasted invite.
pub struct InspectedInvite {
    pub community_id: String,
    pub name: String,
    pub relays: Vec<String>,
    pub channels: Vec<ChannelView>,
    /// The root the invite delivers, and whether its plane anchors it (CORD-05 §1).
    pub root: String,
    pub root_verdict: RootVerdict,
}

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rand::rngs::OsRng.fill_bytes(&mut buf);
    hex::encode(buf)
}

impl BridgeManager {
    /// A relay handle for a list that arrived in an invite: both the bootstrap
    /// relays encoded in the pasted link and the community relays on the event
    /// it resolves to are attacker-reachable, and neither may name a host
    /// inside our network.
    async fn guarded(&self, hub: &Arc<Hub>, relays: &[String]) -> bridge::relays::Relays {
        hub.relays(filter_public_relays(relays, &stock_relays()).await)
    }

    async fn bootstrap_relays(&self, hub: &Arc<Hub>, invite_url: &str) -> anyhow::Result<Relays> {
        let link = parse_invite_link(invite_url).context("not a valid Armada invite URL")?;
        let relays = if link.bootstrap_relays.is_empty() { stock_relays() } else { link.bootstrap_relays };
        Ok(self.guarded(hub, &relays).await)
    }

    /// Resolve and fold a community for the wizard's pairing step (transient,
    /// and on its own connections: the link is whatever was pasted).
    pub async fn inspect_invite(&self, invite_url: &str) -> anyhow::Result<InspectedInvite> {
        let bootstrap = self.bootstrap_relays(&Hub::new(Keys::generate()), invite_url).await?;
        let joined = resolve_invite(invite_url, &bootstrap).await?;
        let m = joined.membership;
        let relays = self.guarded(&Hub::new(Keys::generate()), &m.relays).await;
        let client = ConcordClient::new(m.clone(), Arc::new(relays), Keys::generate());
        client.sync_control().await?;
        Ok(InspectedInvite {
            community_id: m.community_id.clone(),
            name: m.name.clone(),
            relays: m.relays.clone(),
            channels: client.channels(),
            root: m.root.clone(),
            root_verdict: client.root_verdict(),
        })
    }

    /// One sealed master secret per (community, guild): the first channel
    /// mints, the rest reuse, so a Discord user keeps one npub across every
    /// channel bridged between the same server and community. The primary key
    /// makes concurrent activations race-proof: both insert, one wins, both
    /// read back the same row.
    pub async fn shared_master_secret(&self, community_id: &str, guild_id: &str) -> anyhow::Result<Vec<u8>> {
        let candidate = seal(&self.env.seal_key_hex, &random_hex(32))?;
        let db = self.pool.get().await?;
        db.execute(
            "INSERT INTO guild_community_secrets (community_id, discord_guild_id, master_secret_sealed)
             VALUES ($1, $2, $3) ON CONFLICT (community_id, discord_guild_id) DO NOTHING",
            &[&community_id, &guild_id, &candidate],
        )
        .await?;
        let row = db
            .query_one(
                "SELECT master_secret_sealed FROM guild_community_secrets WHERE community_id = $1 AND discord_guild_id = $2",
                &[&community_id, &guild_id],
            )
            .await?;
        Ok(row.get(0))
    }

    /// Give a bridge its bot and move it to `status`, WITHOUT starting it. The
    /// bot is its pairing's (`shared_primary`), or with `own_bot` one minted
    /// for this bridge alone.
    async fn provision(&self, row: &BridgeRow, status: &str, confirm_code: Option<String>, own_bot: bool) -> anyhow::Result<BridgeRow> {
        let (Some(community_id), Some(guild_id)) = (&row.community_id, &row.discord_guild_id) else {
            bail!("bridge must be linked (community + guild) before activation");
        };
        let _identities = self.identities.lock().await;
        // First: it makes the pairing's row the bot is kept on.
        let master = self.shared_master_secret(community_id, guild_id).await?;
        let (primary_sealed, primary_pk) = if own_bot {
            let primary = Keys::generate();
            (seal(&self.env.seal_key_hex, &primary.secret_key().to_secret_hex())?, primary.public_key().to_hex())
        } else {
            self.shared_primary(community_id, guild_id).await?
        };
        // Linking a channel is asking for its bot, so one kicked earlier joins
        // again (as a newly minted one always did); the link's own confirm is
        // where Armada's moderators refuse it.
        self.pool
            .get()
            .await?
            .execute(
                "UPDATE bridges SET master_secret_sealed = $2, primary_sk_sealed = $3, primary_pk = $4,
                   confirm_code = coalesce($5, confirm_code), status = $6, status_detail = NULL,
                   options = options || jsonb_build_object($7::text, true), updated_at = now()
                 WHERE bridge_id = ($1::text)::uuid",
                &[&row.bridge_id, &master, &primary_sealed, &primary_pk, &confirm_code, &status, &REJOIN],
            )
            .await?;
        bridge_by_id(&self.pool, &row.bridge_id).await?.context("bridge vanished during activation")
    }

    /// Mint per-bridge secrets and move draft -> pending_confirm.
    pub async fn activate(&self, row: &BridgeRow) -> anyhow::Result<()> {
        self.activate_group(std::slice::from_ref(row), Some(&random_hex(4))).await
    }

    /// Provision every bridge of a group linked together, then start them
    /// in the background, retried like any start.
    ///
    /// `code: Some` leaves them pending under that one code, so confirming
    /// any of them confirms all. `None` starts them live with no in-channel
    /// confirm, which is only for a link whose consent was already proven: a
    /// request signed by a key that holds Manage Channels in the community,
    /// checked against the same fold the confirm would be (see `authorizes`).
    ///
    /// Every row is provisioned before any starts, so the first request
    /// posted already names the whole group.
    pub async fn activate_group(&self, rows: &[BridgeRow], code: Option<&str>) -> anyhow::Result<()> {
        let (me, rows, code) = (self.arc(), rows.to_vec(), code.map(str::to_owned));
        // In a task of its own: a request ends as its page is reloaded, and would leave some
        // of them provisioned and none started.
        let provisioning = tokio::spawn(async move {
            let status = if code.is_some() { "pending_confirm" } else { "active" };
            let mut provisioned = Vec::with_capacity(rows.len());
            for row in &rows {
                provisioned.push(me.provision(row, status, code.clone(), false).await?);
            }
            tokio::spawn(async move {
                for row in provisioned {
                    me.start_tracked(row, 0).await;
                }
            });
            anyhow::Ok(())
        });
        provisioning.await?
    }

    /// Whether `pubkey` holds `bits` (or owns the community) in the community
    /// an invite resolves to, per a fresh fold of its Control Plane.
    pub async fn authorizes(&self, invite_url: &str, pubkey: &str, bits: u64) -> anyhow::Result<bool> {
        let bootstrap = self.bootstrap_relays(&Hub::new(Keys::generate()), invite_url).await?;
        let joined = resolve_invite(invite_url, &bootstrap).await?;
        let relays = self.guarded(&Hub::new(Keys::generate()), &joined.membership.relays).await;
        let client = ConcordClient::new(joined.membership, Arc::new(relays), Keys::generate());
        client.sync_control().await?;
        Ok(client.is_authorized(pubkey, bits))
    }

    /// Mint the identity of a bridge the server importer created and mark it
    /// active — no in-channel confirm, because the portal custodially owns the
    /// imported community, so the consent that gate exists for is implicit.
    ///
    /// Split from starting because a private channel's key has to reach this
    /// npub before the bridge boots: `start` takes key delivery once, at boot.
    ///
    /// `own_bot` for a private channel on the legacy Roster: it is let in by a
    /// Grant, of which a member has one, written blind as its first edition, so
    /// a second private channel's would contest the first's.
    pub async fn provision_imported(&self, row: &BridgeRow, own_bot: bool) -> anyhow::Result<BridgeRow> {
        self.provision(row, "active", None, own_bot).await
    }

    /// Start an already-provisioned bridge. Safe to retry: `start` is idempotent.
    pub async fn start_imported(&self, row: &BridgeRow) -> anyhow::Result<()> {
        self.start(row).await?;
        // As it stands now: one left to `start_later` may have gone on failing since `row` was read.
        if let Ok(Some(row)) = bridge_by_id(&self.pool, &row.bridge_id).await {
            self.clear_start_failure(&row).await;
        }
        Ok(())
    }

    /// Go on trying to start a bridge that `start_imported` couldn't, as any that is to run.
    pub fn start_later(&self, bridge_id: &str) {
        self.schedule_start_retry(bridge_id, 0);
    }

    fn start<'a>(&'a self, row: &'a BridgeRow) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + 'a>> {
        Box::pin(stage("starting the bridge", START_DEADLINE, self.start_inner(row)))
    }

    async fn start_inner(&self, row: &BridgeRow) -> anyhow::Result<()> {
        let start = {
            let mut starts = lock(&self.starts);
            starts.retain(|_, start| start.strong_count() > 0);
            let start = starts.get(&row.bridge_id).and_then(Weak::upgrade).unwrap_or_default();
            starts.insert(row.bridge_id.clone(), Arc::downgrade(&start));
            start
        };
        let _starting = start.lock().await;
        if self.is_live(&row.bridge_id) {
            return Ok(());
        }
        // `row` may be minutes old, as a boot reads them all at once. A bridge stopped or
        // unlinked since doesn't start, and one confirmed since needs no confirm.
        let Some(row) = &bridge_by_id(&self.pool, &row.bridge_id).await?.filter(|row| runs(&row.status)) else { return Ok(()) };
        // An active bridge mirrors through the shared gateway, so without it
        // there is nothing to attach: defer before folding a whole community.
        if row.status == "active" && self.adapter().is_none() {
            return Err(GatewayUnavailable.into());
        }
        // Before any relay work: nothing it brings up could reach Discord.
        if let (Some(adapter), Some(guild)) = (self.adapter(), row.discord_guild_id.as_deref())
            && adapter.in_guild(guild) == Some(false)
        {
            return Err(BotRemoved.into());
        }
        let (Some(invite_sealed), Some(master_sealed), Some(primary_sealed)) =
            (&row.invite_url_sealed, &row.master_secret_sealed, &row.primary_sk_sealed)
        else {
            bail!("bridge is missing sealed key material");
        };
        let invite_url = unseal(&self.env.seal_key_hex, invite_sealed)?;
        let bootstrap = stage("vetting bootstrap relays", STAGE_DNS, self.bootstrap_relays(&self.bootstrap, &invite_url)).await?;
        // A member stays one when the link it joined through is revoked, expires or
        // is gone (CORD-05 §2): it starts from the keys that link last gave it.
        let membership = match stage("resolving the invite", STAGE_RELAY, resolve_invite(&invite_url, &bootstrap)).await {
            Ok(joined) => {
                self.keep_membership(row, &joined.membership).await;
                joined.membership
            }
            Err(error) => match (error.downcast_ref::<InviteError>(), self.kept_membership(row)) {
                (Some(why), Some(kept)) => {
                    tracing::warn!(bridge = %row.bridge_id, %why, "its invite link can't be read; starting from the community keys it last gave");
                    kept
                }
                _ => return Err(error),
            },
        };

        let primary = Keys::new(SecretKey::from_hex(&unseal(&self.env.seal_key_hex, primary_sealed)?)?);
        // The Control Plane is folded once per community, before any key is
        // accepted: it reads from the root the invite carried, so the roster —
        // and with it, who may vend a channel key — is knowable first.
        let community = stage("community: open, or wait for it", START_DEADLINE, self.community(&membership)).await?;
        let relays = &community.relays;
        // NIP-42 as the bridge's own npub too: relays that gate kind 1059 serve
        // a giftwrap only to the pubkey it is addressed to, and the Direct
        // Invites carrying private-channel keys are addressed to this npub.
        // Under a random identity the bridge could never read its own key
        // deliveries — every private channel an import admitted it to failed
        // "concord channel not found" on every start (2026-09-24).
        relays.register_auth_keys(vec![primary.clone()]);
        let folded = community.runtime.folded().context("community has no fold")?;
        // Refoundings the invite doesn't know of yet, opened with this
        // bridge's own key, before any channel key: the access plane derives
        // from the root. The invite moves only when its creator re-posts it,
        // and nobody re-posts the one an import minted.
        let base = stage("following refoundings", STAGE_RELAY, async { Ok(community.runtime.intake_base_rotations(&primary, &membership, &folded).await) }).await?;
        if base.excluded.is_some() {
            return Err(RefoundedOut.into());
        }
        let (membership, folded) = if base.adopted.is_some() {
            stage("refolding at the new root", STAGE_RELAY, community.runtime.adopt_base(&base.community)).await?;
            (base.community, community.runtime.folded().context("community has no fold")?)
        } else {
            (membership, folded)
        };
        let floor = relays.with_urls(invite_delivery_relays(&[]));
        floor.register_auth_keys(vec![primary.clone()]);
        let intake = stage("scanning for direct invites", STAGE_RELAY, async {
            Ok(intake_direct_invite_keys(&[relays, &floor], &primary, &membership, &folded).await)
        })
        .await?;
        // The ranked Roster's deliveries and rotations, on top of what Direct
        // Invites carried.
        let intake = stage("reading channel key deliveries", STAGE_RELAY, async {
            Ok(intake_access_keys(relays, &primary, &intake.community, &folded).await)
        })
        .await?;
        // This bridge's keys only: see bridge::community on why they are never pooled.
        let channel_id = row.concord_channel_id.as_deref().context("bridge has no concord channel")?;
        let own = bridge::key_intake::only_for(&membership, intake.community, channel_id);
        let client = community.runtime.client_for(own, primary.clone());
        // A moderator's Kick stands until the bridge is let back in, which
        // only its operator's resume does (CORD-02 §5).
        let rejoin = row.options.get(REJOIN).and_then(Value::as_bool) == Some(true);
        if client.member_state(&client.primary_pk()) == Some(MemberState::Kick) {
            if !rejoin {
                return Err(KickedOut.into());
            }
            stage("joining the community again", STAGE_RELAY, client.rejoin(now_ms(), None)).await?;
            tracing::info!(bridge = %row.bridge_id, "joined the community again after a Kick, on its operator's resume");
        }
        if rejoin {
            stage("waiting for a database connection", STAGE_DB, async { Ok(self.pool.get().await?) })
                .await?
                .execute("UPDATE bridges SET options = options - $2 WHERE bridge_id = ($1::text)::uuid", &[&row.bridge_id, &REJOIN])
                .await?;
        }

        // The shared fold is live, but only as live as the last edition to
        // arrive: an import publishes a channel and starts its bridge moments
        // later. A miss earns one fresh fold (shared with the community) first.
        let channel = match client.channel(channel_id) {
            Some(channel) => Some(channel),
            None => {
                stage("re-folding the control plane", STAGE_RELAY, client.sync_control()).await?;
                client.channel(channel_id)
            }
        }
        .ok_or(ChannelNotFound)?;

        // Refresh display names each start, so renames heal. A failed lookup is
        // None, and writing None over a correct name blanked the dashboard on
        // one rate-limited boot; keep what we knew unless Discord answered.
        let adapter = self.adapter();
        let (discord_name, guild_name) = match &adapter {
            Some(a) => {
                let calls = &self.discord_calls;
                let known = |name: Option<String>| {
                    let counter = if name.is_some() { &calls.names_known } else { &calls.names_fetched };
                    counter.fetch_add(1, Ordering::Relaxed);
                    name
                };
                // The gateway's directory first. REST is the fallback, and
                // cosmetic, so bounded and best-effort: a lookup queued behind
                // Discord's ratelimiter has no deadline of its own, and once
                // held a boot worker, and every bridge queued behind it, forever.
                let channel_name = async {
                    let id = row.discord_channel_id.as_deref()?;
                    match known(a.known_channel_name(id)) {
                        Some(name) => Some(name),
                        None => tokio::time::timeout(STAGE_NAMES, a.channel_name(id)).await.ok()?.ok(),
                    }
                };
                let guild_name = async {
                    let id = row.discord_guild_id.as_deref()?;
                    match known(a.known_guild_name(id)) {
                        Some(name) => Some(name),
                        None => tokio::time::timeout(STAGE_NAMES, a.guild_name(id)).await.ok()?.ok(),
                    }
                };
                tokio::join!(channel_name, guild_name)
            }
            None => (None, None),
        };
        stage("waiting for a database connection", STAGE_DB, async { Ok(self.pool.get().await?) })
            .await?
            .execute(
                "UPDATE bridges SET concord_channel_name = $2,
                   discord_channel_name = coalesce($3, discord_channel_name),
                   discord_guild_name = coalesce($4, discord_guild_name)
                 WHERE bridge_id = ($1::text)::uuid",
                &[&row.bridge_id, &channel.name, &discord_name, &guild_name],
            )
            .await?;

        // Four announcements nothing below reads: the join, our giftwrap inbox
        // (so the next key handoff reaches relays we watch), the bot profile,
        // and the command manifest. Awaited in sequence they cost up to four
        // publish timeouts with routing unattached, so they run on their own.
        // All but the join are the bot's, not the channel's: once a run.
        {
            let me = self.arc();
            let client = client.clone();
            let relays_list = membership.relays.clone();
            let picture = adapter.as_ref().and_then(|a| a.bot_avatar_url());
            tokio::spawn(async move {
                let primary = client.primary().clone();
                let mut profile = json!({
                    "name": "Discord <-> Armada Bridge Bot",
                    "about": "Automated bridge account: posts link confirmations and mirrors this channel with a Discord server.",
                    "bot": true,
                });
                if let Some(p) = picture {
                    profile["picture"] = json!(p);
                }
                let commands = bridge_commands();
                let pk = client.primary_pk();
                let announce = async {
                    if !me.claim_announcement(&pk) {
                        return;
                    }
                    let (a, b, c) = tokio::join!(
                        client.publish_dm_relays(&primary, &relays_list),
                        client.publish_profile(&primary, &profile),
                        client.publish_manifest(&commands),
                    );
                    // Its next bridge to start tries again.
                    if a.and(b).and(c).is_err() {
                        lock(&me.announced).remove(&pk);
                    }
                };
                let _ = tokio::join!(client.ensure_joined(now_ms(), None), announce);
            });
        }

        let link = ChannelLink {
            discord_guild_id: row.discord_guild_id.clone().unwrap_or_default(),
            discord_channel_id: row.discord_channel_id.clone().unwrap_or_default(),
            community_id: membership.community_id.clone(),
            concord_channel_id_hex: channel.id_hex.clone(),
            enabled: true,
        };
        let status = if row.status == "active" { LiveStatus::Active } else { LiveStatus::PendingConfirm };
        let rb = Arc::new(Running {
            id: row.bridge_id.clone(),
            client: client.clone(),
            community,
            link,
            confirm_code: row.confirm_code.clone().unwrap_or_default(),
            channel: Mutex::new(channel.clone()),
            status: Mutex::new(status),
            router: RwLock::new(None),
            attachment: Mutex::new(None),
            key_watch: Mutex::new(None),
            rejudge: Mutex::new(None),
            started_ms: now_ms(),
        });
        // Before live chat moves it, or the catch-up would go on from that and pass over
        // what came in between.
        let unread_from = stage("reading how far the channel was read", STAGE_DB, self.unread_from(&rb.id, &rb.link.community_id, &channel)).await?;
        self.attach_chat(&rb, &channel);

        if status == LiveStatus::Active {
            let live_from_ms = now_ms();
            self.attach_routing(&rb, &unseal(&self.env.seal_key_hex, master_sealed)?, &row.options)?;
            // During a boot the catch-up waits for every start to finish.
            // Each one's relay query waits on every relay and holds one of the
            // shared hub's few query slots, and spawned as each bridge came up,
            // two thousand of them queued the starts still to come behind
            // them: a boot took 1090s where the starts alone took 250s
            // (2026-11-11). Live chat is attached already; a catch-up only
            // replays what was missed, and the mapping table dedupes.
            let started = Started { bridge: rb.clone(), live_from_ms, unread_from };
            let now = {
                let mut c = lock(&self.catch_ups);
                if c.0 > 0 {
                    c.1.push(started);
                    None
                } else {
                    Some(started)
                }
            };
            if let Some(started) = now {
                let me = self.arc();
                tokio::spawn(async move { me.catch_up(&started).await });
            }
        } else {
            let content = self.confirm_request(row, &client, &rb.confirm_code).await?;
            // In a read-only Armada channel (or one denying the bridge Send
            // Messages) the request would be held from every reader, and
            // posting it anyway failed the start, which then retried forever.
            // A manager's `/bridge confirm` there still stands, and the portal
            // shows the code, so the bridge waits for it instead.
            match client.refusal(&channel, rb.primary(), concord::kinds::MESSAGE).await {
                Some(refused) => {
                    let detail = format!(
                        "the bridge can't post its confirm request in the Armada channel ({refused}); a member with Manage Channels can still reply there: /bridge confirm {}",
                        rb.confirm_code
                    );
                    tracing::info!(bridge = %rb.id, "{detail}");
                    self.pool
                        .get()
                        .await?
                        .execute("UPDATE bridges SET status_detail = $2 WHERE bridge_id = ($1::text)::uuid", &[&rb.id, &detail])
                        .await?;
                }
                None => {
                    stage("posting the confirm request", STAGE_RELAY, client.send_chat(&channel, SendChat::message(rb.primary(), content))).await?;
                }
            }
        }
        self.go_live(rb).await
    }

    /// Have `rb` run, unless its row has changed since it began to start: one stopped is
    /// taken down again, and one confirmed starts anew.
    async fn go_live(&self, rb: Arc<Running>) -> anyhow::Result<()> {
        // In this order, or a `stop` in between would miss it, and it that `stop`.
        lock(&self.running).insert(rb.id.clone(), rb.clone());
        let row = bridge_by_id(&self.pool, &rb.id).await;
        let is = if rb.status() == LiveStatus::Active { "active" } else { "pending_confirm" };
        if matches!(&row, Ok(Some(row)) if row.status == is) {
            return Ok(());
        }
        self.take_down(&rb.id);
        if row?.is_some_and(|row| runs(&row.status)) {
            let (me, id) = (self.arc(), rb.id.clone());
            tokio::spawn(async move {
                if me.retry_start(&id, 0).await.is_err() {
                    me.schedule_start_retry(&id, 0);
                }
            });
        }
        Ok(())
    }

    /// Stop the bridge if it runs here, and say as who it did.
    fn take_down(&self, bridge_id: &str) -> Option<Arc<ConcordClient>> {
        let rb = lock(&self.running).remove(bridge_id)?;
        rb.halt();
        let mut by_channel = lock(&self.by_discord_channel);
        if by_channel.get(&rb.link.discord_channel_id) == Some(&rb.id) {
            by_channel.remove(&rb.link.discord_channel_id);
        }
        Some(rb.client.clone())
    }

    /// The request a pending bridge posts in its Armada channel. A bridge
    /// linked with others names every channel of the group, because one
    /// confirm approves them all: a moderator must see what they enable.
    async fn confirm_request(&self, row: &BridgeRow, client: &ConcordClient, code: &str) -> anyhow::Result<String> {
        let disclosure = "Bridged messages LEAVE end-to-end encryption and are mirrored to Discord in plaintext.";
        let mut names = Vec::new();
        if let Some(group) = &row.link_group {
            let siblings = self
                .pool
                .get()
                .await?
                .query(
                    "SELECT concord_channel_id FROM bridges WHERE link_group = ($1::text)::uuid AND community_id = $2
                       AND confirm_code = $3 AND status = 'pending_confirm' ORDER BY created_at",
                    &[group, &row.community_id, &code],
                )
                .await?;
            for sibling in siblings {
                let id: Option<String> = sibling.get(0);
                let name = id.as_deref().and_then(|id| client.channel(id)).map_or_else(|| "an unknown channel".to_owned(), |c| format!("#{}", c.name));
                names.push(name);
            }
        }
        Ok(if names.len() > 1 {
            format!(
                "A Discord bridge requests to link {} channels of this community: {}. {disclosure} A member with Manage Channels \
                 can enable all of them by replying here or in any of them:\n/bridge confirm {code}",
                names.len(),
                names.join(", ")
            )
        } else {
            format!(
                "A Discord bridge requests to link this channel. {disclosure} A member with Manage Channels can enable it by replying:\n/bridge confirm {code}"
            )
        })
    }

    /// The runtime for `membership`'s community, opened if no bridge holds it.
    async fn community(&self, membership: &Membership) -> anyhow::Result<Arc<Community>> {
        let slot = {
            let mut slots = lock(&self.communities);
            let failed_lately = |s: &CommunitySlot| s.failed.as_ref().is_some_and(|(at, _)| at.elapsed() < COMMUNITY_REOPEN_AFTER);
            slots.retain(|_, slot| Arc::strong_count(slot) > 1 || slot.try_lock().map_or(true, |s| s.live.strong_count() > 0 || failed_lately(&s)));
            slots.entry(community_key(membership)).or_default().clone()
        };
        let mut slot = slot.lock().await;
        if let Some(live) = slot.live.upgrade() {
            return Ok(live);
        }
        if let Some((at, error)) = &slot.failed
            && at.elapsed() < COMMUNITY_REOPEN_AFTER
        {
            bail!("opening the community failed {}s ago: {error}", at.elapsed().as_secs());
        }
        let opened = async {
            let hub = self.communities_hub.clone();
            let relays = stage("vetting community relays", STAGE_DNS, async { Ok(self.guarded(&hub, &membership.relays).await) }).await?;
            let on_cursor = self.cursor_handler(&membership.community_id);
            let runtime =
                stage("folding the control plane", STAGE_RELAY, CommunityRuntime::open(membership.clone(), Arc::new(relays.clone()), Some(on_cursor))).await?;
            let me = self.me.clone();
            runtime.set_on_excluded(Arc::new(move |bridge_id: String| {
                let Some(me) = me.upgrade() else { return };
                tokio::spawn(async move {
                    if let Err(error) = me.stop(&bridge_id, "paused", Some(REFOUNDED_OUT_DETAIL)).await {
                        tracing::error!(bridge = %bridge_id, error = %format!("{error:#}"), "could not pause a bridge a Refounding removed");
                    }
                });
            }));
            let me = self.me.clone();
            runtime.set_on_kicked(Arc::new(move |bridge_id: String| {
                let Some(me) = me.upgrade() else { return };
                tokio::spawn(async move {
                    if let Err(error) = me.pause_kicked(&bridge_id).await {
                        tracing::error!(bridge = %bridge_id, error = %format!("{error:#}"), "could not pause a bridge a moderator kicked");
                    }
                });
            }));
            // A fold with no channels is no relay having answered, not a
            // community without channels: one has a bridge into it. Kept, it
            // would fail every bridge of the community "channel not found"
            // until the live fold caught up.
            if runtime.folded().is_none_or(|f| f.channels.is_empty()) {
                bail!("the control plane came back empty");
            }
            Ok(Arc::new(Community { runtime, relays }))
        };
        match opened.await {
            Ok(community) => {
                *slot = CommunitySlot { live: Arc::downgrade(&community), failed: None };
                Ok(community)
            }
            Err(error) => {
                slot.failed = Some((Instant::now(), format!("{error:#}")));
                Err(error)
            }
        }
    }

    /// Store how far a community's live chat was read.
    fn cursor_handler(&self, community_id: &str) -> bridge::client::CursorHandler {
        let (store, community_id) = (self.store.clone(), community_id.to_owned());
        Arc::new(move |stream_pk: String, at: u64| {
            let (store, community_id) = (store.clone(), community_id.clone());
            tokio::spawn(async move {
                let _ = store.cursor_set(&community_id, &stream_pk, at).await;
            });
        })
    }

    /// Deliver the bridge's channel chat to its handler, over its community's
    /// shared subscription (which also follows rekeys).
    fn attach_chat(&self, rb: &Arc<Running>, channel: &ChannelView) {
        let (me, weak_rb) = (self.me.clone(), Arc::downgrade(rb));
        let on_chat = Arc::new(move |chat: OpenedChat| {
            let (Some(me), Some(rb)) = (me.upgrade(), weak_rb.upgrade()) else { return };
            tokio::spawn(async move {
                if let Err(error) = me.on_concord_chat(&rb, chat).await {
                    tracing::error!(bridge = %rb.id, error = %format!("{error:#}"), "concord handler failed");
                }
            });
        });
        *lock(&rb.attachment) = Some(rb.community.runtime.attach(&rb.id, rb.client.clone(), channel.clone(), on_chat));
        // A private channel's key rotates (a ban, a revoke); a public one's
        // derives from the root. The shared runtime moves the chat REQ once
        // this bridge's client holds the new key.
        if channel.private {
            let runtime = Arc::downgrade(&rb.community.runtime);
            let on_change = Arc::new(move || {
                if let Some(runtime) = runtime.upgrade() {
                    runtime.refresh();
                }
            });
            *lock(&rb.key_watch) = Some(rb.client.follow_channel_keys(&channel.id_hex, on_change));
        }
    }

    /// From when on `channel` is still to be read for the bridge `bridge_id`, if it was
    /// read before: never from before the bridge first went live, since another may have
    /// read it until then.
    async fn unread_from(&self, bridge_id: &str, community_id: &str, channel: &ChannelView) -> anyhow::Result<Option<u64>> {
        let Some(cursor) = self.store.cursor_get(community_id, channel).await? else { return Ok(None) };
        // A small overlap absorbs relay clock skew; dedupe eats the rest.
        let sql = "SELECT greatest($2::bigint, floor(extract(epoch FROM announced_at))::bigint) FROM bridges
                   WHERE bridge_id = ($1::text)::uuid AND announced_at IS NOT NULL";
        let row = self.pool.get().await?.query_opt(sql, &[&bridge_id, &(cursor.saturating_sub(60) as i64)]).await?;
        Ok(row.map(|row| row.get::<_, i64>(0) as u64))
    }

    /// Bounded catch-up after downtime: replay the wraps from `unread_from` on
    /// through the router (the mapping table dedupes). A channel never read
    /// before starts live-only, deliberately, so a fresh bridge does not replay
    /// stored history into Discord. Its next start goes on from this one,
    /// whether or not anything is said until then. Live chat moves the cursor
    /// only from then on.
    async fn backfill_missed(&self, rb: &Arc<Running>, live_from_ms: u64, unread_from: Option<u64>) -> anyhow::Result<()> {
        let channel = rb.channel();
        let (chats, read_to) = match unread_from {
            Some(since) => rb.client.backfill_channel(&channel, since, 500).await?,
            None => (vec![], Some(live_from_ms / 1000)),
        };
        let Some(router) = rb.router() else { return Ok(()) };
        let chats = router.without_deleted(chats, &rb.link);
        let mut mirrored = 0;
        for chat in chats {
            if bridge::router::waits(&chat) {
                // Its time may be an hour off, and other bridges wait for this one's end.
                let (me, rb) = (self.arc(), rb.clone());
                tokio::spawn(async move { me.mirror_missed(&rb, &chat).await });
            } else if self.mirror_missed(rb, &chat).await {
                mirrored += 1;
            }
        }
        // Stopped meanwhile, so not all of them went out: its next start goes on from where
        // this one did.
        if rb.router().is_none() {
            return Ok(());
        }
        if let Some(at) = read_to {
            self.store.cursor_set(&rb.link.community_id, &channel.current().key.pk_hex(), at).await?;
        }
        if let Some(attachment) = &*lock(&rb.attachment) {
            attachment.caught_up();
        }
        if mirrored > 0 {
            tracing::info!(bridge = %rb.id, mirrored, "backfilled missed messages");
        }
        Ok(())
    }

    /// Mirror one Armada post a bridge missed; true when it went out.
    async fn mirror_missed(&self, rb: &Arc<Running>, chat: &OpenedChat) -> bool {
        let Some(router) = rb.router() else { return false };
        match router.on_concord_chat(chat, &rb.link).await {
            Ok(ids) => return !ids.is_empty(),
            Err(error) if is_missing_permissions(&error) => self.alert_missing_webhook_permission(rb).await,
            Err(error) => tracing::warn!(bridge = %rb.id, rumor = %chat.rumor_id(), error = %format!("{error:#}"), "backfill mirror failed"),
        }
        false
    }

    /// Discord-side catch-up after downtime: replay what the Discord channel
    /// said since the newest message this bridge mirrored in either direction.
    ///
    /// The gateway only delivers what happens while connected, so every restart
    /// dropped whatever Discord said meanwhile — seven hours of it on
    /// 2026-09-23. A channel with nothing mirrored yet has no anchor and is left
    /// alone: history is the importer's job, not a restart's. Its next start goes
    /// on from this one. Stops at `live_from_ms`, when routing attached, or it
    /// would race the live path.
    async fn catch_up_discord(&self, rb: &Arc<Running>, live_from_ms: u64) -> anyhow::Result<()> {
        if self.env.discord_bot_token.is_empty() || rb.router().is_none() {
            return Ok(());
        }
        let db = self.pool.get().await?;
        // A channel whose history import hasn't finished belongs to the
        // importer, which publishes oldest first: mid-run the largest mirrored
        // snowflake is wherever it had got to, and a catch-up from there races
        // it over the same messages with only a check-then-insert between them.
        let importing = db
            .query_opt(
                "SELECT 1 FROM imports i, jsonb_array_elements(i.plan->'channels') c
                 WHERE i.status IN ('publishing', 'wiring', 'history')
                   AND c->>'discordId' = $1
                   AND (c->>'history')::boolean AND c->>'historyDoneAt' IS NULL
                 LIMIT 1",
                &[&rb.link.discord_channel_id],
            )
            .await?;
        if importing.is_some() {
            return Ok(());
        }
        // The same for history the channel map asked for: the copy reads the
        // channel up to now, so what a catch-up would replay is in it anyway.
        let copying = db
            .query_opt(
                "SELECT 1 FROM bridges WHERE bridge_id = ($1::text)::uuid
                   AND history->>'direction' = 'discord' AND history->>'state' IN ('pending', 'running')",
                &[&rb.id],
            )
            .await?;
        if copying.is_some() {
            return Ok(());
        }
        drop(db);
        let Some(anchor) = self.discord_anchor(&rb.id, &rb.link, live_from_ms).await? else {
            return self.caught_up_to(&rb.id, &snowflake_at(live_from_ms)).await;
        };
        let adapter = self.adapter();
        // The bot was removed from the server: REST can only answer 403.
        if adapter.as_ref().and_then(|a| a.in_guild(&rb.link.discord_guild_id)) == Some(false) {
            return Ok(());
        }
        let last_known = adapter.and_then(|a| a.last_message_id(&rb.link.discord_channel_id));
        if !catch_up_needed(&anchor, last_known) {
            self.discord_calls.catch_ups_skipped.fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }
        self.discord_calls.catch_ups_fetched.fetch_add(1, Ordering::Relaxed);
        let io = CatchUp { manager: self, rb };
        let result = replay_discord_since(&anchor, live_from_ms as i64, DISCORD_CATCHUP_MAX, &io).await?;
        if result.mirrored > 0 {
            tracing::info!(bridge = %rb.id, mirrored = result.mirrored, "caught up missed Discord messages");
        }
        if result.capped {
            tracing::warn!(bridge = %rb.id, "Discord catch-up stopped at {DISCORD_CATCHUP_MAX} messages");
        }
        // One stopped meanwhile mirrored none of the last it read.
        if let Some(read_to) = result.read_to.filter(|_| self.env.catch_up_since_ms.is_none() && rb.router().is_some()) {
            self.caught_up_to(&rb.id, &read_to).await?;
        }
        Ok(())
    }

    /// Store that a bridge has read its Discord channel up to the message `read_to`.
    async fn caught_up_to(&self, bridge_id: &str, read_to: &str) -> anyhow::Result<()> {
        let sql = "UPDATE bridges SET options = options || jsonb_build_object('discordCaughtUpTo', $2::text) WHERE bridge_id = ($1::text)::uuid";
        self.pool.get().await?.execute(sql, &[&bridge_id, &read_to]).await?;
        Ok(())
    }
}

/// The id of a Discord message sent at `ms`, or rather the least one of them all.
fn snowflake_at(ms: u64) -> String {
    const DISCORD_EPOCH_MS: u64 = 1_420_070_400_000;
    (ms.saturating_sub(DISCORD_EPOCH_MS) << 22).to_string()
}

impl BridgeManager {
    /// The newest message of its Discord channel that the bridge `bridge_id` had dealt with
    /// before it was live at `live_from_ms`, if any.
    ///
    /// It is the largest snowflake mirrored, never the newest row: created_at is when WE
    /// wrote a row, and a history import writes old messages now. The snowflake is Discord's
    /// own clock. A row from after that start is of a live message, or of one a catch-up
    /// posted, and what the bridge missed is older; one from before the bridge first went
    /// live is another's.
    ///
    /// Or the newest message a previous catch-up read, if later. Messages it read and
    /// skipped (bots, commands, failures) leave no row, so a channel whose newest traffic is
    /// never mirrored kept its anchor where it was and re-read the same 500 messages on
    /// every boot (two bridges, every boot of 2026-10-15/16). An operator's
    /// DISCORD_CATCHUP_SINCE asks to replay from an older point on purpose, so it ignores
    /// this.
    async fn discord_anchor(&self, bridge_id: &str, link: &ChannelLink, live_from_ms: u64) -> anyhow::Result<Option<String>> {
        let before_ms = self.env.catch_up_since_ms.unwrap_or(live_from_ms as i64);
        let honour_mark = self.env.catch_up_since_ms.is_none();
        let row = self
            .pool
            .get()
            .await?
            .query_one(
                "SELECT greatest(
                   (SELECT max(discord_message_id::numeric) FROM messages
                    WHERE tenant_id = 'default' AND discord_channel_id = $1 AND community_id = $2
                      AND created_at < to_timestamp($3::bigint / 1000.0)
                      AND created_at >= (SELECT announced_at FROM bridges WHERE bridge_id = ($5::text)::uuid)),
                   (SELECT (options->>'discordCaughtUpTo')::numeric FROM bridges
                    WHERE $4 AND bridge_id = ($5::text)::uuid AND options->>'discordCaughtUpTo' ~ '^[0-9]+$')
                 )::text AS anchor",
                &[&link.discord_channel_id, &link.community_id, &before_ms, &honour_mark, &bridge_id],
            )
            .await?;
        Ok(row.get(0))
    }
}

struct CatchUp<'a> {
    manager: &'a BridgeManager,
    rb: &'a Arc<Running>,
}

#[async_trait]
impl CatchUpIo for CatchUp<'_> {
    async fn fetch_after(&self, after_id: &str) -> anyhow::Result<Option<Vec<RestMessage>>> {
        let m = self.manager;
        m.rest.bot_channel_messages_after(&m.env.discord_bot_token, &self.rb.link.discord_channel_id, after_id, 100).await
    }

    async fn already_mirrored(&self, message_id: &str) -> bool {
        let Ok(db) = self.manager.pool.get().await else { return false };
        db.query_opt(
            "SELECT 1 FROM messages WHERE tenant_id = 'default' AND discord_message_id = $1 AND community_id = $2 LIMIT 1",
            &[&message_id, &self.rb.link.community_id],
        )
        .await
        .is_ok_and(|r| r.is_some())
    }

    async fn mirror(&self, message: &RestMessage) -> bool {
        // A bridge stopped mid-replay has no router; the rest is moot.
        let Some(router) = self.rb.router() else { return false };
        let link = &self.rb.link;
        let inbound = rest_to_inbound(message, &link.discord_guild_id, &link.discord_channel_id);
        match router.on_discord_message(inbound, link).await {
            Ok(rumor) => rumor.is_some(),
            Err(error) => {
                tracing::warn!(bridge = %self.rb.id, message = %message.id, error = %format!("{error:#}"), "catch-up of Discord message failed");
                false
            }
        }
    }
}

impl BridgeManager {
    async fn on_concord_chat(&self, rb: &Arc<Running>, chat: OpenedChat) -> anyhow::Result<()> {
        if rb.status() == LiveStatus::PendingConfirm {
            let Some(code) = (chat.kind() == concord::kinds::MESSAGE).then(|| CONFIRM_RE.captures(chat.content().trim())).flatten() else {
                return Ok(());
            };
            if !code[1].eq_ignore_ascii_case(&rb.confirm_code) || !rb.client.is_authorized(chat.author(), perm::MANAGE_CHANNELS) {
                return Ok(());
            }
            // The whole group the channel was linked with goes live together:
            // its request named every channel in it (see `confirm_request`).
            // Bounded to the same community and code, so a group id can never
            // reach past what that message showed.
            let sql = format!(
                "UPDATE bridges SET status = 'active', status_detail = NULL, updated_at = now()
                 WHERE status = 'pending_confirm' AND (bridge_id = ($1::text)::uuid OR (
                   link_group IS NOT NULL
                   AND link_group = (SELECT link_group FROM bridges WHERE bridge_id = ($1::text)::uuid)
                   AND community_id = $2 AND confirm_code = $3))
                 RETURNING {BRIDGE_COLUMNS}"
            );
            let rows: Vec<BridgeRow> = self
                .pool
                .get()
                .await?
                .query(&sql, &[&rb.id, &rb.link.community_id, &rb.confirm_code])
                .await?
                .iter()
                .map(BridgeRow::from_row)
                .collect();
            for row in rows {
                let Some(target) = lock(&self.running).get(&row.bridge_id).cloned() else {
                    // Not running here (failing to start): it is active now,
                    // and routing attaches on its next start.
                    continue;
                };
                *lock(&target.status) = LiveStatus::Active;
                let attached = row.master_secret_sealed.as_deref().context("no master secret").and_then(|sealed| {
                    let master = unseal(&self.env.seal_key_hex, sealed)?;
                    self.attach_routing(&target, &master, &row.options)
                });
                if let Err(error) = attached {
                    if error.is::<GatewayUnavailable>() {
                        // Confirmed while the gateway was down. The row stays
                        // active, and the reconnect starts every such bridge that
                        // isn't running. Don't sever, and don't claim it's live.
                        tracing::warn!(bridge = %target.id, "confirmed while Discord gateway down; starting again once it is back");
                        self.take_down(&target.id);
                        self.schedule_start_retry(&target.id, 0);
                        continue;
                    }
                    // The others of its group were confirmed too.
                    tracing::error!(bridge = %target.id, error = %format!("{error:#}"), "couldn't go live once confirmed");
                    continue;
                }
                // There is nothing to catch up on, but its next start goes on from here.
                let live_from_ms = now_ms();
                let caught_up = async {
                    self.caught_up_to(&target.id, &snowflake_at(live_from_ms)).await?;
                    self.backfill_missed(&target, live_from_ms, None).await
                };
                if let Err(error) = caught_up.await {
                    tracing::warn!(bridge = %target.id, error = %format!("{error:#}"), "couldn't store where the channel was confirmed");
                }
                let _ = target
                    .client
                    .send_chat(&target.channel(), SendChat::message(target.primary(), "Bridge confirmed. This channel is now mirrored with Discord."))
                    .await;
            }
            return Ok(());
        }
        if self.on_role_command(rb, &chat).await || self.on_unlink_command(rb, &chat).await {
            return Ok(());
        }
        let Some(router) = rb.router() else { return Ok(()) };
        match router.on_concord_chat(&chat, &rb.link).await {
            Err(error) if is_missing_permissions(&error) => {
                self.alert_missing_webhook_permission(rb).await;
                Ok(())
            }
            other => other.map(drop),
        }
    }

    /// One-time alert that the bot cannot mirror into its Discord channel for
    /// want of Manage Webhooks. Claimed on the row first (survives restarts,
    /// fires once), then announced where people will see it: the Concord
    /// channel, which always works, and best effort the Discord channel itself
    /// (a plain bot message needs only Send Messages). The bridge stays active;
    /// mirroring resumes on its own once the permission is granted.
    async fn alert_missing_webhook_permission(&self, rb: &Arc<Running>) {
        let detail = "the bot is missing Manage Webhooks in the linked Discord channel; Armada messages can't mirror there until it's granted";
        let claimed = async {
            self.pool
                .get()
                .await?
                .query_opt(
                    "UPDATE bridges SET perm_alerted_at = now(), status_detail = $2
                     WHERE bridge_id = ($1::text)::uuid AND perm_alerted_at IS NULL RETURNING 1",
                    &[&rb.id, &detail],
                )
                .await
                .map_err(anyhow::Error::from)
        };
        if !matches!(claimed.await, Ok(Some(_))) {
            return;
        }
        tracing::warn!(bridge = %rb.id, "{detail}");
        let text = "Heads up: the Discord bridge bot is missing the \"Manage Webhooks\" permission in the linked channel, so \
                    messages from here aren't being mirrored to Discord. A Discord admin can grant the bot Manage Webhooks on \
                    that channel to restore it.";
        let _ = rb.client.send_chat(&rb.channel(), SendChat::message(rb.primary(), text)).await;
        if let Some(adapter) = self.adapter() {
            let _ = adapter
                .notice(&rb.link.discord_channel_id, "I can't mirror Armada messages into this channel until I'm granted the \"Manage Webhooks\" permission here.")
                .await;
        }
    }

    fn attach_routing(&self, rb: &Arc<Running>, master_secret_hex: &str, options: &Value) -> anyhow::Result<()> {
        // The boot path guards this earlier; this covers a live confirm that
        // races the gateway being down. Erroring — never severing — is the
        // point: a missing gateway is not the community going away.
        let adapter = self.adapter().ok_or(GatewayUnavailable)?;
        let mut router_options = RouterOptions {
            bridge_edits: options.get("edits") == Some(&Value::Bool(true)),
            admit: Some(self.admitter.clone()),
            ..Default::default()
        };
        if !self.env.blossom_server.is_empty() {
            let servers = bridge::blossom::blossom_servers(&self.env.blossom_server);
            router_options.blobs = Some(Arc::new(bridge::blossom::BlossomStore::new(servers)?));
        }
        if !self.env.klipy_api_key.is_empty() {
            router_options.klipy = Some(Arc::new(bridge::klipy::KlipyClient::new(self.env.klipy_api_key.clone(), reqwest::Client::new())));
        }
        let router = BridgeRouter::new(
            rb.client.clone(),
            PuppetCache::new(master_secret_hex),
            self.store.clone() as Arc<dyn MappingStore>,
            adapter.clone(),
            Arc::new(Kind0ProfileResolver::new(rb.client.relays().clone())),
            SelfIds { application_id: adapter.application_id(), webhook_ids: adapter.own_webhook_ids() },
            router_options,
        );
        let router = Arc::new(router);
        *rb.rejudge.lock().unwrap_or_else(|e| e.into_inner()) = Some(bridge::router::rejudge_on_change(Arc::downgrade(&router), rb.link.clone()));
        *rb.router.write().unwrap_or_else(|e| e.into_inner()) = Some(router);
        lock(&self.by_discord_channel).insert(rb.link.discord_channel_id.clone(), rb.id.clone());
        let (me, rb) = (self.arc(), rb.clone());
        tokio::spawn(async move {
            me.announce_bridge(&rb).await;
            // After the welcome, so a copy of Armada history lands below it.
            me.resume_history(&rb).await;
        });
        Ok(())
    }

    /// One-time welcome in both directions when a bridge goes live. Once per
    /// bridge EVER, not per process: routing re-attaches on every restart, so
    /// the sent-ness is claimed on the row first. A crash between claim and
    /// send drops the welcome, the better failure than greeting on every deploy.
    async fn announce_bridge(&self, rb: &Arc<Running>) {
        let claimed = async {
            self.pool
                .get()
                .await?
                .query_opt("UPDATE bridges SET announced_at = now() WHERE bridge_id = ($1::text)::uuid AND announced_at IS NULL RETURNING 1", &[&rb.id])
                .await
                .map_err(anyhow::Error::from)
        };
        if !matches!(claimed.await, Ok(Some(_))) {
            return;
        }
        let _ = rb.client.send_chat(&rb.channel(), SendChat::message(rb.primary(), "This channel is now mirrored with Discord.")).await;
        if let Some(adapter) = self.adapter() {
            let message = WebhookMessage {
                username: "Armada Bridge".into(),
                content: "This channel is now mirrored with an Armada community. /help lists what this bot answers.".into(),
                ..Default::default()
            };
            let _ = bridge::router::WebhookSender::send(adapter.as_ref(), &rb.link, message).await;
        }
    }

    pub async fn stop(&self, bridge_id: &str, status: &str, detail: Option<&str>) -> anyhow::Result<()> {
        self.cancel_start_retry(bridge_id);
        // Read before the keys are cleared below: its bot may have to leave.
        let unlinked = if status == "unlinked" { bridge_by_id(&self.pool, bridge_id).await? } else { None };
        let client = self.take_down(bridge_id);
        let db = self.pool.get().await?;
        if status == "unlinked" {
            db.execute(
                "UPDATE bridges SET status = 'unlinked', status_detail = $2, invite_url_sealed = NULL,
                   master_secret_sealed = NULL, primary_sk_sealed = NULL, options = options - 'pausedFor' - 'resumeTo', updated_at = now()
                 WHERE bridge_id = ($1::text)::uuid",
                &[&bridge_id, &detail],
            )
            .await?;
        } else {
            db.execute(
                // One unlinked while it failed to start stays so.
                "UPDATE bridges SET status = $2, status_detail = $3, options = options - 'pausedFor' - 'resumeTo', updated_at = now()
                 WHERE bridge_id = ($1::text)::uuid AND status <> 'unlinked'",
                &[&bridge_id, &status, &detail],
            )
            .await?;
        }
        drop(db);
        // One that was starting may have gone live before its row said not to.
        let client = self.take_down(bridge_id).or(client);
        if let Some(row) = unlinked
            && let Some(keys) = self.release_identity(&row).await?
        {
            let me = self.arc();
            tokio::spawn(me.leave_community(row, client, keys));
        }
        Ok(())
    }

    /// Resume a bridge. One paused for a Kick brings back every bridge that
    /// Kick paused: the bot they share is let back in, or it isn't.
    pub async fn resume(&self, bridge_id: &str) -> anyhow::Result<()> {
        let row = bridge_by_id(&self.pool, bridge_id).await?.context("no such bridge")?;
        let kicked = row.status == "paused" && row.options.get(PAUSED_FOR).and_then(Value::as_str) == Some(KICKED);
        let others = if kicked && row.primary_pk.is_some() { self.kicked_with(&row).await? } else { vec![] };
        let first = self.mark_resumed(&row).await?;
        let mut rest = Vec::with_capacity(others.len());
        for other in &others {
            match self.mark_resumed(other).await {
                Ok(fresh) => rest.push(fresh),
                // Its channel was linked anew meanwhile, which keeps it.
                Err(error) => tracing::warn!(bridge = %other.bridge_id, error = %format!("{error:#}"), "not resumed with the bridge it shares a bot with"),
            }
        }
        self.start_tracked(first, 0).await;
        if !rest.is_empty() {
            let me = self.arc();
            tokio::spawn(async move {
                for row in rest {
                    me.start_tracked(row, 0).await;
                }
            });
        }
        Ok(())
    }

    /// Move a stopped bridge back to the status it resumes to, not started.
    async fn mark_resumed(&self, row: &BridgeRow) -> anyhow::Result<BridgeRow> {
        let bridge_id = &row.bridge_id;
        // A pause the portal made records what it paused, so a pending link
        // stays pending (still owed its in-channel confirm) when resumed by hand.
        let resume_to = row.options.get(RESUME_TO).and_then(Value::as_str);
        let next = if row.status == "paused" && resume_to == Some("pending_confirm") {
            "pending_confirm"
        } else if row.status == "paused" {
            "active"
        } else if row.confirm_code.is_some() && !self.is_live(bridge_id) {
            "pending_confirm"
        } else {
            "active"
        };
        // Resuming a bridge a moderator kicked is letting it back in: its
        // next start joins again.
        let rejoin = row.status == "paused" && row.options.get(PAUSED_FOR).and_then(Value::as_str) == Some(KICKED);
        self.pool
            .get()
            .await?
            .execute(
                "UPDATE bridges SET status = $2,
                   options = (options - 'pausedFor' - 'resumeTo') || CASE WHEN $3 THEN jsonb_build_object($4::text, true) ELSE '{}'::jsonb END,
                   updated_at = now()
                 WHERE bridge_id = ($1::text)::uuid",
                &[&bridge_id, &next, &rejoin, &REJOIN],
            )
            .await?;
        bridge_by_id(&self.pool, bridge_id).await?.context("no such bridge")
    }

    /// `start` with failure treated as transient rather than terminal. A start
    /// that throws leaves the row in its status — still holding the
    /// one-bridge-per-channel slot, so no duplicate can be minted mid-outage —
    /// records when the failing streak began (in options, so it survives
    /// restarts), and retries with backoff. A sever only happens once the streak
    /// outlives START_FAILURE_SEVER_AFTER: a single relay window where nobody
    /// answered used to sever permanently, and severed rows are never retried.
    fn start_tracked(&self, row: BridgeRow, attempt: u32) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            if self.is_live(&row.bridge_id) {
                return;
            }
            match self.start(&row).await {
                // Stopped while it started, or to start anew.
                Ok(()) if !self.is_live(&row.bridge_id) => {}
                Ok(()) => self.clear_start_failure(&row).await,
                Err(error) if error.is::<BotRemoved>() => {
                    if let Err(error) = self.pause_bot_removed(&row.bridge_id, &row.status).await {
                        tracing::error!(bridge = %row.bridge_id, error = %format!("{error:#}"), "could not pause a bridge whose server removed the bot");
                    }
                }
                Err(error) if error.is::<RefoundedOut>() => {
                    tracing::warn!(bridge = %row.bridge_id, "a Refounding removed this bridge; pausing");
                    if let Err(error) = self.stop(&row.bridge_id, "paused", Some(REFOUNDED_OUT_DETAIL)).await {
                        tracing::error!(bridge = %row.bridge_id, error = %format!("{error:#}"), "could not pause a bridge a Refounding removed");
                    }
                }
                Err(error) if error.is::<KickedOut>() => {
                    tracing::warn!(bridge = %row.bridge_id, "a moderator kicked this bridge; pausing");
                    if let Err(error) = self.pause_kicked(&row.bridge_id).await {
                        tracing::error!(bridge = %row.bridge_id, error = %format!("{error:#}"), "could not pause a bridge a moderator kicked");
                    }
                }
                Err(error) if error.is::<GatewayUnavailable>() => {
                    // Not a start failure: the community is fine, the local
                    // gateway is down. Retry without touching the sever streak.
                    tracing::warn!(bridge = %row.bridge_id, attempt = attempt + 1, "deferring start, Discord gateway down");
                    self.schedule_start_retry(&row.bridge_id, attempt);
                }
                Err(error) => {
                    // The bookkeeping is best-effort; the retry is not. A throw
                    // here once killed the process 70 minutes into a boot.
                    if let Err(bookkeeping) = self.handle_start_failure(&row, &start_failure_detail(&error), attempt).await {
                        tracing::error!(bridge = %row.bridge_id, error = %bookkeeping, "could not record start failure; retrying anyway");
                        self.schedule_start_retry(&row.bridge_id, attempt);
                    }
                }
            }
        })
    }

    /// Keep the community keys `row` started with, sealed, when they changed: what a
    /// later start falls back on (see `start_inner`). Best-effort, like the start marker.
    async fn keep_membership(&self, row: &BridgeRow, membership: &Membership) {
        let Ok(json) = serde_json::to_string(membership) else { return };
        if row.membership_sealed.as_deref().and_then(|s| unseal(&self.env.seal_key_hex, s).ok()).as_deref() == Some(json.as_str()) {
            return;
        }
        let kept = async {
            let sealed = seal(&self.env.seal_key_hex, &json)?;
            self.pool
                .get()
                .await?
                .execute("UPDATE bridges SET membership_sealed = $2 WHERE bridge_id = ($1::text)::uuid", &[&row.bridge_id, &sealed])
                .await?;
            anyhow::Ok(())
        };
        if let Err(error) = kept.await {
            tracing::warn!(bridge = %row.bridge_id, error = %format!("{error:#}"), "could not keep the community keys a start used");
        }
    }

    /// The community keys `row` last started with, if any were kept.
    fn kept_membership(&self, row: &BridgeRow) -> Option<Membership> {
        let json = unseal(&self.env.seal_key_hex, row.membership_sealed.as_deref()?).ok()?;
        serde_json::from_str(&json).ok()
    }

    /// Pause a bridge a moderator kicked, marked as such so its operator's
    /// resume has it join again, as it was (pending or active).
    pub async fn pause_kicked(&self, bridge_id: &str) -> anyhow::Result<()> {
        let live = lock(&self.running).get(bridge_id).map(|rb| rb.status());
        let was = match live {
            Some(LiveStatus::PendingConfirm) => "pending_confirm",
            Some(_) => "active",
            None => match bridge_by_id(&self.pool, bridge_id).await? {
                Some(row) if row.status == "pending_confirm" => "pending_confirm",
                _ => "active",
            },
        };
        self.stop(bridge_id, "paused", Some(KICKED_DETAIL)).await?;
        self.pool
            .get()
            .await?
            .execute(
                "UPDATE bridges SET options = (options - 'startFailedAt') || jsonb_build_object($2::text, $3::text, $4::text, $5::text)
                 WHERE bridge_id = ($1::text)::uuid",
                &[&bridge_id, &PAUSED_FOR, &KICKED, &RESUME_TO, &was],
            )
            .await?;
        Ok(())
    }

    /// Pause a bridge whose Discord server the bot is no longer in, marked as
    /// the portal's pause so `resume_bot_removed` can lift it. A person's pause
    /// carries no mark and is never lifted for them.
    async fn pause_bot_removed(&self, bridge_id: &str, was: &str) -> anyhow::Result<()> {
        self.stop(bridge_id, "paused", Some(BOT_REMOVED_DETAIL)).await?;
        self.pool
            .get()
            .await?
            .execute(
                "UPDATE bridges SET options = (options - 'startFailedAt') || jsonb_build_object($2::text, $3::text, $4::text, $5::text)
                 WHERE bridge_id = ($1::text)::uuid",
                &[&bridge_id, &PAUSED_FOR, &BOT_REMOVED, &RESUME_TO, &was],
            )
            .await?;
        self.discord_calls.removed.fetch_add(1, Ordering::Relaxed);
        tracing::info!(bridge = %bridge_id, "paused: the bot was removed from its Discord server");
        Ok(())
    }

    /// Servers holding bridges the portal paused because the bot was removed.
    async fn bot_removed_guilds(&self) -> anyhow::Result<Vec<String>> {
        let rows = self
            .pool
            .get()
            .await?
            .query(
                "SELECT DISTINCT discord_guild_id FROM bridges
                 WHERE status = 'paused' AND options->>'pausedFor' = $1 AND discord_guild_id IS NOT NULL",
                &[&BOT_REMOVED],
            )
            .await?;
        Ok(rows.iter().map(|r| r.get(0)).collect())
    }

    /// The bot is in `guild_id` again: put back every bridge there the portal
    /// paused for its absence, as it was, and return them to start. One whose
    /// channel has since been linked by another bridge stays paused: the
    /// one-bridge-per-channel index would refuse it, and the newer link wins.
    async fn resume_bot_removed(&self, guild_id: &str) -> anyhow::Result<Vec<BridgeRow>> {
        let sql = format!(
            "UPDATE bridges b SET status = CASE WHEN b.options->>'resumeTo' = 'pending_confirm' THEN 'pending_confirm' ELSE 'active' END,
               status_detail = NULL, options = b.options - 'pausedFor' - 'resumeTo', updated_at = now()
             WHERE b.status = 'paused' AND b.options->>'pausedFor' = $2 AND b.discord_guild_id = $1
               AND NOT EXISTS (
                 SELECT 1 FROM bridges o WHERE (o.discord_channel_id = b.discord_channel_id
                     OR (o.community_id = b.community_id AND o.concord_channel_id = b.concord_channel_id))
                   AND o.status IN ('pending_confirm', 'active') AND o.bridge_id <> b.bridge_id)
             RETURNING {}",
            BRIDGE_COLUMNS.replace("bridge_id::text", "b.bridge_id::text")
        );
        let rows: Vec<BridgeRow> = self.pool.get().await?.query(&sql, &[&guild_id, &BOT_REMOVED]).await?.iter().map(BridgeRow::from_row).collect();
        if !rows.is_empty() {
            tracing::info!(guild = guild_id, count = rows.len(), "bot is back in a Discord server; resuming its bridges");
        }
        Ok(rows)
    }

    /// GUILD_DELETE for a server the bot was removed from: pause what runs there.
    async fn on_guild_removed(&self, guild_id: &str) {
        let affected: Vec<(String, LiveStatus)> =
            lock(&self.running).values().filter(|rb| rb.link.discord_guild_id == guild_id).map(|rb| (rb.id.clone(), rb.status())).collect();
        for (id, status) in affected {
            let was = if status == LiveStatus::PendingConfirm { "pending_confirm" } else { "active" };
            if let Err(error) = self.pause_bot_removed(&id, was).await {
                tracing::error!(bridge = %id, error = %format!("{error:#}"), "could not pause a bridge whose server removed the bot");
            }
        }
    }

    /// GUILD_CREATE: on connect for every server, and when the bot is added to
    /// one. Boot handles the first kind itself; after it, this resumes.
    async fn on_guild_available(&self, guild_id: &str) {
        if !self.booted.load(Ordering::SeqCst) {
            return;
        }
        match self.resume_bot_removed(guild_id).await {
            Ok(rows) => {
                for row in rows {
                    self.start_tracked(row, 0).await;
                }
            }
            Err(error) => tracing::error!(guild = guild_id, error = %format!("{error:#}"), "could not resume bridges for a server the bot rejoined"),
        }
    }

    async fn handle_start_failure(&self, row: &BridgeRow, detail: &str, attempt: u32) -> anyhow::Result<()> {
        let db = self.pool.get().await?;
        // A marker that is not a timestamp counts as none, and is replaced.
        let streak = db
            .query_opt(
                "SELECT CASE WHEN options->>'startFailedAt' ~ '^\\d{4}-\\d{2}-\\d{2}T'
                        THEN (options->>'startFailedAt')::timestamptz <= now() - $2::text::interval END AS expired
                 FROM bridges WHERE bridge_id = ($1::text)::uuid AND status IN ('active', 'pending_confirm')",
                &[&row.bridge_id, &START_FAILURE_SEVER_AFTER],
            )
            .await?;
        // Stopped or unlinked while it was failing.
        let Some(streak) = streak else { return Ok(()) };
        match streak.get::<_, Option<bool>>("expired") {
            Some(true) => return self.mark_severed(&row.bridge_id, detail).await,
            Some(false) => {
                db.execute("UPDATE bridges SET status_detail = $2, updated_at = now() WHERE bridge_id = ($1::text)::uuid", &[&row.bridge_id, &detail])
                    .await?;
            }
            None => {
                db.execute(
                    "UPDATE bridges SET options = options || jsonb_build_object('startFailedAt',
                       to_char(now() AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"')),
                       status_detail = $2, updated_at = now()
                     WHERE bridge_id = ($1::text)::uuid",
                    &[&row.bridge_id, &detail],
                )
                .await?;
            }
        }
        tracing::warn!(bridge = %row.bridge_id, attempt = attempt + 1, "start failed, will retry: {detail}");
        self.schedule_start_retry(&row.bridge_id, attempt);
        Ok(())
    }

    fn schedule_start_retry(&self, bridge_id: &str, attempt: u32) {
        let mut timers = lock(&self.start_retries);
        if timers.get(bridge_id).is_some_and(|t| !t.is_finished()) {
            return;
        }
        let delay = jittered(START_RETRY_BASE, START_RETRY_MAX, attempt);
        let (me, id) = (self.me.clone(), bridge_id.to_owned());
        let timer = tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let Some(me) = me.upgrade() else { return };
            lock(&me.start_retries).remove(&id);
            if let Err(error) = me.retry_start(&id, attempt + 1).await {
                tracing::error!(bridge = %id, error = %format!("{error:#}"), "retry failed before starting; rescheduling");
                me.schedule_start_retry(&id, attempt + 1);
            }
        });
        timers.insert(bridge_id.to_owned(), timer);
    }

    async fn retry_start(&self, bridge_id: &str, attempt: u32) -> anyhow::Result<()> {
        if self.is_live(bridge_id) {
            return Ok(());
        }
        // Re-read the row: an operator may have paused or unlinked the bridge
        // while the retry was pending, and that decision wins.
        let Some(row) = bridge_by_id(&self.pool, bridge_id).await? else { return Ok(()) };
        if runs(&row.status) {
            self.start_tracked(row, attempt).await;
        }
        Ok(())
    }

    fn cancel_start_retry(&self, bridge_id: &str) {
        if let Some(timer) = lock(&self.start_retries).remove(bridge_id) {
            timer.abort();
        }
    }

    /// Forget that `row`, which started, was failing to. Failing at this is not a failed
    /// start, so it is only logged.
    async fn clear_start_failure(&self, row: &BridgeRow) {
        self.cancel_start_retry(&row.bridge_id);
        if row.options.get("startFailedAt").is_none() {
            return;
        }
        tracing::info!(bridge = %row.bridge_id, "recovered from failing start");
        let sql = "UPDATE bridges SET options = options - 'startFailedAt', status_detail = NULL, updated_at = now() WHERE bridge_id = ($1::text)::uuid";
        let cleared = async { anyhow::Ok(self.pool.get().await?.execute(sql, &[&row.bridge_id]).await?) };
        if let Err(error) = cleared.await {
            tracing::warn!(bridge = %row.bridge_id, error = %format!("{error:#}"), "could not clear start-failure marker");
        }
    }

    async fn mark_severed(&self, bridge_id: &str, detail: &str) -> anyhow::Result<()> {
        self.cancel_start_retry(bridge_id);
        tracing::error!(bridge = %bridge_id, "severed: {detail}");
        // Drop the streak marker so a manual resume after a sever starts a
        // fresh grace window instead of instantly re-severing on one failure.
        self.pool
            .get()
            .await?
            .execute(
                "UPDATE bridges SET status = 'severed', status_detail = $2, options = options - 'startFailedAt', updated_at = now()
                 WHERE bridge_id = ($1::text)::uuid",
                &[&bridge_id, &detail],
            )
            .await?;
        Ok(())
    }

    fn help_text() -> &'static str {
        "Commands (Armada side): /bridge confirm <code> approves a pending bridge link; /bridge role [<name> | off | auto] chooses the Role Discord members are given; /bridge unlink stops mirroring the channel."
    }

    /// Any `/command` posted in a bridged channel is answered, never silently
    /// swallowed; unbridged channels stay silent.
    ///
    /// Only a human typing in Discord issues a command. Our webhook relays
    /// Armada messages verbatim, so a `/claim` sent from Armada arrives here as
    /// a webhook post; answering it — or any bot, our own replies included —
    /// let a reply that itself began with `/claim` re-trigger forever.
    fn handle_bot_command(&self, msg: &CommandMessage) -> bool {
        if msg.author_bot || msg.webhook_id.is_some() {
            return false;
        }
        let Some(command) = parse_bot_command(&msg.content) else { return false };
        if self.active_router_for(&msg.channel_id).is_none() {
            return false; // not ours: another bot may own it
        }
        let Some(adapter) = self.adapter() else { return false };
        let (channel, id) = (msg.channel_id.clone(), msg.id.clone());
        tokio::spawn(async move {
            let text = if command == "help" { Self::help_text().to_owned() } else { format!("Unknown command /{command}. {}", Self::help_text()) };
            if let Err(error) = adapter.reply(&channel, &id, &text).await {
                tracing::error!(%command, error = %format!("{error:#}"), "command reply failed");
            }
        });
        true
    }
}

/// The gateway's view of the manager. Weak, so the adapter does not keep a
/// stopped manager alive.
struct ManagerEvents(Weak<BridgeManager>);

macro_rules! route {
    ($self:ident, $channel:expr, |$router:ident, $link:ident| $call:expr) => {{
        let Some(manager) = $self.0.upgrade() else { return };
        let Some((rb, $router)) = manager.active_router_for($channel) else { return };
        let $link = &rb.link;
        if let Err(error) = $call {
            if is_missing_permissions(&error) {
                manager.alert_missing_webhook_permission(&rb).await;
            } else {
                tracing::error!(bridge = %rb.id, error = %format!("{error:#}"), "discord handler failed");
            }
        }
    }};
}

#[async_trait]
impl DiscordEvents for ManagerEvents {
    async fn on_message(&self, msg: DiscordInboundMessage) {
        let channel = msg.channel_id.clone();
        route!(self, &channel, |router, link| router.on_discord_message(msg, link).await)
    }
    fn on_bot_command(&self, msg: &CommandMessage) -> bool {
        self.0.upgrade().is_some_and(|m| m.handle_bot_command(msg))
    }
    async fn on_message_update(&self, msg: DiscordInboundMessage) {
        route!(self, &msg.channel_id, |router, link| router.on_discord_edit(&msg, link).await)
    }
    async fn on_message_delete(&self, del: DiscordMessageDelete) {
        route!(self, &del.channel_id, |router, link| router.on_discord_delete(&del, link).await)
    }
    async fn on_reaction_add(&self, r: DiscordReaction) {
        route!(self, &r.channel_id, |router, link| router.on_discord_reaction(&r, link).await)
    }
    async fn on_reaction_remove(&self, r: DiscordReaction) {
        route!(self, &r.channel_id, |router, link| router.on_discord_reaction_remove(&r, link).await)
    }
    async fn on_guild_available(&self, guild_id: String) {
        if let Some(manager) = self.0.upgrade() {
            manager.on_guild_available(&guild_id).await;
        }
    }
    async fn on_guild_removed(&self, guild_id: String) {
        if let Some(manager) = self.0.upgrade() {
            manager.on_guild_removed(&guild_id).await;
        }
    }
    async fn on_typing(&self, t: TypingEvent) {
        if t.bot {
            return;
        }
        route!(self, &t.channel_id, |router, link| router.on_discord_typing(&t.user_id, link).await)
    }
}

/// What a failed start tells the bridge's owner on the dashboard. An invite link
/// that no longer works reaches here only when no community keys were kept from
/// an earlier start (see `start_inner`): it never will again, so say what to do.
fn start_failure_detail(error: &anyhow::Error) -> String {
    match error.downcast_ref::<InviteError>() {
        Some(why @ (InviteError::Revoked | InviteError::Expired)) => format!(
            "This bridge can't start: {why}, and it has no community keys saved from an earlier start to go on without it. \
             Unlink it, then bridge the channel again with a new invite link from the community."
        ),
        _ => format!("{error:#}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bridge_whose_invite_was_revoked_is_told_what_to_do() {
        let revoked = anyhow::Error::new(InviteError::Revoked).context("resolving the invite");
        let detail = start_failure_detail(&revoked);
        assert!(detail.starts_with("This bridge can't start: this invite link has been revoked, and it has no community keys"), "{detail}");
        assert!(detail.contains("with a new invite link"), "{detail}");
        assert!(start_failure_detail(&anyhow::Error::new(InviteError::Expired)).contains("this invite link has expired"));
        // Anything else is reported as it was.
        let other = anyhow::anyhow!("no relay answered").context("community: open, or wait for it");
        assert_eq!(start_failure_detail(&other), "community: open, or wait for it: no relay answered");
    }

    const SEAL_KEY: &str = "abababababababababababababababababababababababababababababababab";

    async fn test_pool() -> Option<Pool> {
        let url = std::env::var("DATABASE_URL").unwrap_or_else(|_| "postgres://postgres:test@127.0.0.1:55432/bridge".into());
        let pool = bridge::db::connect(&url, 2).ok()?;
        if tokio::time::timeout(Duration::from_secs(3), pool.get()).await.ok()?.is_err() {
            eprintln!("skipping: no database at DATABASE_URL");
            return None;
        }
        bridge::db::migrate(&pool).await.unwrap();
        Some(pool)
    }

    fn env() -> PortalEnv {
        PortalEnv::from_env(|k| match k {
            "PORTAL_SEAL_KEY" => Some(SEAL_KEY.into()),
            "DATABASE_URL" => Some("postgres://unused".into()),
            _ => None,
        })
        .unwrap()
    }

    #[tokio::test]
    async fn one_master_secret_per_community_and_guild() {
        let Some(pool) = test_pool().await else { return };
        let community = format!("test-shared-secret-{}", std::process::id());
        let mgr = BridgeManager::new(pool.clone(), env());
        let first = unseal(SEAL_KEY, &mgr.shared_master_secret(&community, "100000000000000001").await.unwrap()).unwrap();
        let again = unseal(SEAL_KEY, &mgr.shared_master_secret(&community, "100000000000000001").await.unwrap()).unwrap();
        assert_eq!(first, again);
        let p = |m: &str| bridge::puppets::derive_puppet(m, "200000000000000002").unwrap().pk;
        assert_eq!(p(&first), p(&again));
        let other = unseal(SEAL_KEY, &mgr.shared_master_secret(&community, "100000000000000009").await.unwrap()).unwrap();
        assert_ne!(first, other);
        pool.get().await.unwrap().execute("DELETE FROM guild_community_secrets WHERE community_id = $1", &[&community]).await.unwrap();
    }

    async fn insert_bridge(pool: &Pool, guild: &str, channel: &str, status: &str) -> String {
        let id: String = pool
            .get()
            .await
            .unwrap()
            .query_one(
                "INSERT INTO bridges (bridge_id, owner_discord_id, status, discord_guild_id, discord_channel_id, options)
                 VALUES (gen_random_uuid(), 'owner', $3, $1, $2, '{}') RETURNING bridge_id::text",
                &[&guild, &channel, &status],
            )
            .await
            .unwrap()
            .get(0);
        id
    }

    async fn status_of(pool: &Pool, id: &str) -> (String, Value) {
        let row = bridge_by_id(pool, id).await.unwrap().unwrap();
        (row.status, row.options)
    }

    #[tokio::test]
    async fn a_bot_removed_pause_is_lifted_when_the_bot_returns_and_a_persons_never_is() {
        let Some(pool) = test_pool().await else { return };
        let mgr = BridgeManager::new(pool.clone(), env());
        let guild = format!("9{}", std::process::id());
        let ch = |n: u32| format!("{guild}{n}");
        let active = insert_bridge(&pool, &guild, &ch(1), "active").await;
        let pending = insert_bridge(&pool, &guild, &ch(2), "pending_confirm").await;
        let by_hand = insert_bridge(&pool, &guild, &ch(3), "active").await;
        let taken = insert_bridge(&pool, &guild, &ch(4), "active").await;

        mgr.pause_bot_removed(&active, "active").await.unwrap();
        mgr.pause_bot_removed(&pending, "pending_confirm").await.unwrap();
        mgr.pause_bot_removed(&taken, "active").await.unwrap();
        mgr.pause_bot_removed(&by_hand, "active").await.unwrap();
        let (status, options) = status_of(&pool, &active).await;
        assert_eq!((status.as_str(), options[PAUSED_FOR].as_str()), ("paused", Some(BOT_REMOVED)));
        // A person pausing it themselves takes the pause over: no mark.
        mgr.stop(&by_hand, "paused", None).await.unwrap();
        assert!(status_of(&pool, &by_hand).await.1.get(PAUSED_FOR).is_none());
        // Meanwhile someone linked another bridge to one of the channels.
        insert_bridge(&pool, &guild, &ch(4), "active").await;

        assert!(mgr.bot_removed_guilds().await.unwrap().contains(&guild));
        let resumed: Vec<String> = mgr.resume_bot_removed(&guild).await.unwrap().into_iter().map(|r| r.bridge_id).collect();
        assert_eq!(resumed.len(), 2);
        assert_eq!(status_of(&pool, &active).await.0, "active");
        // Still owed its in-channel confirm.
        assert_eq!(status_of(&pool, &pending).await.0, "pending_confirm");
        assert!(status_of(&pool, &pending).await.1.get(RESUME_TO).is_none());
        assert_eq!(status_of(&pool, &by_hand).await.0, "paused");
        assert_eq!(status_of(&pool, &taken).await.0, "paused", "the newer link keeps the channel");

        pool.get().await.unwrap().execute("DELETE FROM bridges WHERE discord_guild_id = $1", &[&guild]).await.unwrap();
    }

    #[tokio::test]
    async fn a_kicked_bridge_joins_again_only_when_its_operator_resumes_it() {
        let Some(pool) = test_pool().await else { return };
        let mgr = BridgeManager::new(pool.clone(), env());
        let guild = format!("8{}", std::process::id());
        let kicked = insert_bridge(&pool, &guild, &format!("{guild}1"), "pending_confirm").await;
        let by_hand = insert_bridge(&pool, &guild, &format!("{guild}2"), "active").await;

        mgr.pause_kicked(&kicked).await.unwrap();
        let (status, options) = status_of(&pool, &kicked).await;
        assert_eq!((status.as_str(), options[PAUSED_FOR].as_str(), options[RESUME_TO].as_str()), ("paused", Some(KICKED), Some("pending_confirm")));
        mgr.resume(&kicked).await.unwrap();
        let (status, options) = status_of(&pool, &kicked).await;
        assert_eq!(status, "pending_confirm", "still owed its in-channel confirm");
        assert_eq!(options.get(REJOIN), Some(&Value::Bool(true)), "its next start joins again");
        assert!(options.get(PAUSED_FOR).is_none());

        // Resuming any other pause lets nobody back in.
        mgr.stop(&by_hand, "paused", None).await.unwrap();
        mgr.resume(&by_hand).await.unwrap();
        assert!(status_of(&pool, &by_hand).await.1.get(REJOIN).is_none());

        pool.get().await.unwrap().execute("DELETE FROM bridges WHERE discord_guild_id = $1", &[&guild]).await.unwrap();
    }

    async fn link(pool: &Pool, guild: &str, channel: &str, community: &str) -> BridgeRow {
        let id = insert_bridge(pool, guild, channel, "draft").await;
        pool.get().await.unwrap().execute("UPDATE bridges SET community_id = $2 WHERE bridge_id::text = $1", &[&id, &community]).await.unwrap();
        bridge_by_id(pool, &id).await.unwrap().unwrap()
    }

    #[tokio::test]
    async fn a_servers_channels_share_one_bot_let_go_with_the_last_of_them() {
        let Some(pool) = test_pool().await else { return };
        let mgr = BridgeManager::new(pool.clone(), env());
        let guild = format!("4{}", std::process::id());
        let community = format!("test-shared-bot-{guild}");
        let ch = |n: u32| format!("{guild}{n}");
        let (a, b) = (link(&pool, &guild, &ch(1), &community).await, link(&pool, &guild, &ch(2), &community).await);
        let (a, b) = tokio::join!(mgr.provision(&a, "active", None, false), mgr.provision(&b, "pending_confirm", None, false));
        let (a, b) = (a.unwrap(), b.unwrap());
        assert_eq!(a.primary_pk, b.primary_pk, "raced links settle on one bot");
        assert_eq!(a.options[REJOIN], Value::Bool(true), "a bot kicked earlier joins again for a new link");
        let key = |r: &BridgeRow| Keys::parse(&unseal(SEAL_KEY, r.primary_sk_sealed.as_deref().unwrap()).unwrap()).unwrap().public_key().to_hex();
        assert_eq!(Some(key(&a)), a.primary_pk);
        let own = link(&pool, &guild, &ch(3), &community).await;
        let own = mgr.provision(&own, "active", None, true).await.unwrap();
        assert_ne!(own.primary_pk, a.primary_pk);

        // A paused bridge still needs the bot; only the last one gone frees it.
        let unlink = async |r: &BridgeRow| {
            pool.get().await.unwrap().execute("UPDATE bridges SET status = 'unlinked' WHERE bridge_id::text = $1", &[&r.bridge_id]).await.unwrap();
            mgr.release_identity(r).await.unwrap().map(|k| k.public_key().to_hex())
        };
        pool.get().await.unwrap().execute("UPDATE bridges SET status = 'paused' WHERE bridge_id::text = $1", &[&b.bridge_id]).await.unwrap();
        assert_eq!(unlink(&a).await, None);
        assert_eq!(unlink(&own).await, own.primary_pk, "a bot of its own goes with its one channel");
        assert_eq!(unlink(&b).await, b.primary_pk);
        let again = link(&pool, &guild, &ch(1), &community).await;
        assert_ne!(mgr.provision(&again, "active", None, false).await.unwrap().primary_pk, a.primary_pk, "a new link mints a new bot");

        let db = pool.get().await.unwrap();
        db.execute("DELETE FROM bridges WHERE discord_guild_id = $1", &[&guild]).await.unwrap();
        db.execute("DELETE FROM guild_community_secrets WHERE community_id = $1", &[&community]).await.unwrap();
    }

    /// As its request does when the page is reloaded.
    #[tokio::test]
    async fn channels_whose_link_is_given_up_on_halfway_are_linked_all_the_same() {
        let Some(pool) = test_pool().await else { return };
        let mgr = BridgeManager::new(pool.clone(), env());
        let guild = format!("5{}", std::process::id());
        let community = format!("test-given-up-{guild}");
        let mut rows = Vec::new();
        for n in 1..=3 {
            rows.push(link(&pool, &guild, &format!("{guild}{n}"), &community).await);
        }
        assert!(tokio::time::timeout(Duration::ZERO, mgr.activate_group(&rows, Some("c0de"))).await.is_err());
        let db = pool.get().await.unwrap();
        let linked = async || -> i64 {
            // Not by its status, which a start that fails changes at once.
            let sql = "SELECT count(*) FROM bridges WHERE discord_guild_id = $1 AND status <> 'draft' AND confirm_code = 'c0de'";
            db.query_one(sql, &[&guild]).await.unwrap().get(0)
        };
        let all = async {
            while linked().await < 3 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), all).await.expect("all three are linked");

        db.execute("DELETE FROM bridges WHERE discord_guild_id = $1", &[&guild]).await.unwrap();
        db.execute("DELETE FROM guild_community_secrets WHERE community_id = $1", &[&community]).await.unwrap();
    }

    #[tokio::test]
    async fn resuming_a_kicked_bridge_resumes_every_bridge_its_bot_was_kicked_from() {
        let Some(pool) = test_pool().await else { return };
        let mgr = BridgeManager::new(pool.clone(), env());
        let guild = format!("3{}", std::process::id());
        let community = format!("test-kicked-together-{guild}");
        let mut ids = Vec::new();
        for n in 1..=4 {
            let row = link(&pool, &guild, &format!("{guild}{n}"), &community).await;
            ids.push(mgr.provision(&row, "active", None, false).await.unwrap().bridge_id);
        }
        // The last was paused by its operator, not by the Kick.
        mgr.stop(&ids[3], "paused", None).await.unwrap();
        for id in &ids[..3] {
            mgr.pause_kicked(id).await.unwrap();
        }
        // Meanwhile the third's Discord channel was linked anew.
        insert_bridge(&pool, &guild, &format!("{guild}3"), "active").await;

        mgr.resume(&ids[0]).await.unwrap();
        for id in &ids[..2] {
            let (status, options) = status_of(&pool, id).await;
            assert_eq!((status.as_str(), options.get(REJOIN)), ("active", Some(&Value::Bool(true))));
        }
        assert_eq!(status_of(&pool, &ids[2]).await.0, "paused", "the newer link keeps the channel");
        assert_eq!(status_of(&pool, &ids[3]).await.0, "paused");

        for id in &ids {
            mgr.cancel_start_retry(id);
        }
        let db = pool.get().await.unwrap();
        db.execute("DELETE FROM bridges WHERE discord_guild_id = $1", &[&guild]).await.unwrap();
        db.execute("DELETE FROM guild_community_secrets WHERE community_id = $1", &[&community]).await.unwrap();
    }

    #[tokio::test]
    async fn a_bridge_keeps_the_community_keys_it_started_with_for_a_link_that_is_gone() {
        let Some(pool) = test_pool().await else { return };
        let mgr = BridgeManager::new(pool.clone(), env());
        // A guild of its own: the other tests' run beside it and clear theirs.
        let guild = format!("6{}", std::process::id());
        let id = insert_bridge(&pool, &guild, &format!("{guild}1"), "active").await;
        let row = bridge_by_id(&pool, &id).await.unwrap().unwrap();
        assert!(mgr.kept_membership(&row).is_none(), "nothing kept before a start");

        let membership = Membership::mint("Zarya", &"aa".repeat(32), vec!["wss://relay.test".into()], 0);
        mgr.keep_membership(&row, &membership).await;
        let row = bridge_by_id(&pool, &id).await.unwrap().unwrap();
        assert_eq!(mgr.kept_membership(&row), Some(membership.clone()));
        let sealed = row.membership_sealed.clone().unwrap();
        assert!(!String::from_utf8_lossy(&sealed).contains(&membership.root), "sealed, never in the clear");

        // The same keys again write nothing; new ones replace them.
        mgr.keep_membership(&row, &membership).await;
        let row = bridge_by_id(&pool, &id).await.unwrap().unwrap();
        assert_eq!(row.membership_sealed.as_deref(), Some(&sealed[..]));
        let rotated = Membership::mint("Zarya", &"aa".repeat(32), vec![], 0);
        mgr.keep_membership(&row, &rotated).await;
        assert_eq!(mgr.kept_membership(&bridge_by_id(&pool, &id).await.unwrap().unwrap()), Some(rotated));

        pool.get().await.unwrap().execute("DELETE FROM bridges WHERE discord_guild_id = $1", &[&guild]).await.unwrap();
    }

    /// A Discord that keeps the text of what is posted there.
    #[derive(Default)]
    struct Posted(Mutex<Vec<String>>);

    #[async_trait]
    impl bridge::router::WebhookSender for Posted {
        async fn send(&self, _: &ChannelLink, message: WebhookMessage) -> anyhow::Result<String> {
            let mut posted = lock(&self.0);
            posted.push(message.content);
            Ok(posted.len().to_string())
        }
        async fn delete(&self, _: &ChannelLink, _: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn edit(&self, _: &ChannelLink, _: &str, _: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn react(&self, _: &ChannelLink, _: &str, _: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn unreact(&self, _: &ChannelLink, _: &str, _: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn send_typing(&self, _: &ChannelLink) -> anyhow::Result<()> {
            Ok(())
        }
    }

    /// An active bridge as a start leaves it, in a community of its own with one channel,
    /// which posts to `discord`.
    async fn running(mgr: &BridgeManager, id: &str, discord: Arc<Posted>) -> Arc<Running> {
        running_on(mgr, id, discord, bridge::relays::MemoryRelay::new()).await
    }

    async fn running_on(mgr: &BridgeManager, id: &str, discord: Arc<Posted>, relay: bridge::relays::MemoryRelay) -> Arc<Running> {
        use bridge::relays::RelayLike;
        use concord::control::{build_channel_edition, build_metadata_edition, seal_edition};
        use concord::edition::EditionMeta;
        let owner = Keys::generate();
        let owner_pk = owner.public_key().to_hex();
        let membership = Membership::mint("Test", &owner_pk, vec![], 0);
        let first = EditionMeta::first(&owner_pk, None);
        let channel_id = concord::random32();
        let editions =
            [build_metadata_edition(&membership.id(), &json!({ "name": "Test" }), &first), build_channel_edition(&channel_id, &json!({ "name": "general", "private": false }), &first)];
        for edition in editions {
            relay.inject(seal_edition(&edition.unwrap(), &membership.control_write_stream().unwrap(), &owner).unwrap());
        }
        let on_cursor = mgr.cursor_handler(&membership.community_id);
        let runtime = CommunityRuntime::open(membership.clone(), Arc::new(relay.clone()), Some(on_cursor)).await.unwrap();
        let client = runtime.client_for(membership.clone(), Keys::generate());
        let channel = client.channel(&hex::encode(channel_id)).unwrap();
        let link = ChannelLink {
            discord_guild_id: "1".into(),
            discord_channel_id: "2".into(),
            community_id: membership.community_id.clone(),
            concord_channel_id_hex: channel.id_hex.clone(),
            enabled: true,
        };
        let router = BridgeRouter::new(
            client.clone(),
            PuppetCache::new(SEAL_KEY),
            Arc::new(bridge::store::MemoryMappingStore::default()),
            discord,
            Arc::new(Kind0ProfileResolver::new(Arc::new(relay) as Arc<dyn RelayLike>)),
            SelfIds { application_id: String::new(), webhook_ids: Default::default() },
            RouterOptions::default(),
        );
        Arc::new(Running {
            id: id.into(),
            client,
            community: Arc::new(Community { runtime, relays: mgr.bootstrap.relays(vec![]) }),
            link,
            confirm_code: String::new(),
            channel: Mutex::new(channel),
            status: Mutex::new(LiveStatus::Active),
            router: RwLock::new(Some(Arc::new(router))),
            attachment: Mutex::default(),
            key_watch: Mutex::default(),
            rejudge: Mutex::default(),
            started_ms: now_ms(),
        })
    }

    #[tokio::test]
    async fn a_bridge_runs_only_as_its_row_says_when_its_start_ends() {
        let Some(pool) = test_pool().await else { return };
        let mgr = BridgeManager::new(pool.clone(), env());
        let guild = format!("1{}", std::process::id());
        let id = insert_bridge(&pool, &guild, &format!("{guild}1"), "active").await;
        let read = async || bridge_by_id(&pool, &id).await.unwrap().unwrap();
        let set = async |status: &str| {
            pool.get().await.unwrap().execute("UPDATE bridges SET status = $2, status_detail = 'why' WHERE bridge_id = ($1::text)::uuid", &[&id, &status]).await.unwrap();
        };
        let boot = read().await;
        let rb = running(&mgr, &id, Arc::default()).await;

        // Nothing changed since: it runs, and a stop ends that.
        mgr.go_live(rb).await.unwrap();
        assert!(mgr.is_live(&id));
        mgr.stop(&id, "paused", None).await.unwrap();
        assert!(!mgr.is_live(&id));

        // Paused while it started: taken down, not left to mirror until the next restart.
        let rb = running(&mgr, &id, Arc::default()).await;
        mgr.go_live(rb.clone()).await.unwrap();
        assert!(!mgr.is_live(&id) && rb.router().is_none());
        // Confirmed while it started: that start is of no use either.
        set("active").await;
        *lock(&rb.status) = LiveStatus::PendingConfirm;
        mgr.go_live(rb).await.unwrap();
        assert!(!mgr.is_live(&id));

        // Paused as it goes live, before its row says so.
        let rb = running(&mgr, &id, Arc::default()).await;
        let other = test_pool().await.unwrap();
        let mut held = other.get().await.unwrap();
        let row = held.transaction().await.unwrap();
        row.execute("SELECT 1 FROM bridges WHERE bridge_id = ($1::text)::uuid FOR UPDATE", &[&id]).await.unwrap();
        let stopping = tokio::spawn({
            let (mgr, id) = (mgr.arc(), id.clone());
            async move { mgr.stop(&id, "paused", None).await }
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        mgr.go_live(rb).await.unwrap();
        assert!(mgr.is_live(&id));
        row.commit().await.unwrap();
        stopping.await.unwrap().unwrap();
        assert!(!mgr.is_live(&id));
        set("active").await;

        // Its turn at a boot may come long after its row was read. Without a gateway, one
        // that is to run says so.
        assert!(mgr.start(&boot).await.unwrap_err().is::<GatewayUnavailable>());
        set("unlinked").await;
        mgr.start(&boot).await.unwrap();
        // Nor does what went wrong with a start concern one that isn't to run.
        mgr.handle_start_failure(&boot, "no relay answered", 0).await.unwrap();
        mgr.stop(&id, "severed", Some("the invite is gone")).await.unwrap();
        let row = read().await;
        assert_eq!((row.status.as_str(), row.status_detail.as_deref()), ("unlinked", Some("why")));
        assert!(!lock(&mgr.start_retries).contains_key(&id));

        pool.get().await.unwrap().execute("DELETE FROM bridges WHERE discord_guild_id = $1", &[&guild]).await.unwrap();
    }

    #[tokio::test]
    async fn a_second_start_of_a_bridge_waits_for_the_first() {
        let Some(pool) = test_pool().await else { return };
        let mgr = BridgeManager::new(pool.clone(), env());
        let guild = format!("2{}", std::process::id());
        let id = insert_bridge(&pool, &guild, &format!("{guild}1"), "active").await;
        let row = bridge_by_id(&pool, &id).await.unwrap().unwrap();

        let first = Arc::new(tokio::sync::Mutex::new(()));
        lock(&mgr.starts).insert(id.clone(), Arc::downgrade(&first));
        let held = first.lock().await;
        let mut second = mgr.start(&row);
        assert!(tokio::time::timeout(Duration::from_millis(200), &mut second).await.is_err());
        let rb = running(&mgr, &id, Arc::default()).await;
        lock(&mgr.running).insert(id.clone(), rb.clone());
        drop(held);
        second.await.unwrap();
        assert!(Arc::ptr_eq(&lock(&mgr.running)[&id], &rb));

        pool.get().await.unwrap().execute("DELETE FROM bridges WHERE discord_guild_id = $1", &[&guild]).await.unwrap();
    }

    #[tokio::test]
    async fn a_bridge_its_import_starts_after_all_is_failing_no_more() {
        let Some(pool) = test_pool().await else { return };
        let mgr = BridgeManager::new(pool.clone(), env());
        let guild = format!("13{}", std::process::id());
        let id = insert_bridge(&pool, &guild, &format!("{guild}1"), "active").await;
        // The import read it before a retry of the portal's own failed.
        let row = bridge_by_id(&pool, &id).await.unwrap().unwrap();
        mgr.handle_start_failure(&row, "no key yet", 0).await.unwrap();
        assert!(lock(&mgr.start_retries).contains_key(&id));
        let rb = running(&mgr, &id, Arc::default()).await;
        lock(&mgr.running).insert(id.clone(), rb);
        mgr.start_imported(&row).await.unwrap();
        let now = bridge_by_id(&pool, &id).await.unwrap().unwrap();
        assert_eq!((now.status_detail, now.options.get("startFailedAt")), (None, None));
        assert!(!lock(&mgr.start_retries).contains_key(&id));

        pool.get().await.unwrap().execute("DELETE FROM bridges WHERE discord_guild_id = $1", &[&guild]).await.unwrap();
    }

    #[tokio::test]
    async fn a_start_catches_up_from_how_far_the_channel_was_read() {
        let Some(pool) = test_pool().await else { return };
        let mgr = BridgeManager::new(pool.clone(), env());

        let discord = Arc::new(Posted::default());
        let relay = bridge::relays::MemoryRelay::new();
        let rb = running_on(&mgr, "test", discord.clone(), relay.clone()).await;
        let (client, membership, mut channel) = (rb.client.clone(), rb.client.community(), rb.channel());
        let cursor = async |channel: &ChannelView| mgr.store.cursor_get(&membership.community_id, channel).await.unwrap();
        let said = || lock(&discord.0).clone();
        client.send_chat(&channel, SendChat::message(&Keys::generate(), "while it was down")).await.unwrap();
        let alice = Keys::generate();
        let (gone, _) = client.send_chat(&channel, SendChat::message(&alice, "taken back")).await.unwrap();
        let of_it = SendChat { kind: concord::kinds::DELETE, tags: vec![vec!["e".into(), gone.id]], ..SendChat::message(&alice, "") };
        client.send_chat(&channel, of_it).await.unwrap();

        // Its first start has nowhere to go on from, but the next one does.
        assert_eq!(cursor(&channel).await, None);
        let started = now_ms() - 5_000;
        mgr.backfill_missed(&rb, started, None).await.unwrap();
        assert_eq!((cursor(&channel).await, said().len()), (Some(started / 1000), 0));
        // That no relay answers isn't that nothing was missed.
        relay.cut_short(1);
        mgr.backfill_missed(&rb, now_ms(), cursor(&channel).await).await.unwrap_err();
        assert_eq!(cursor(&channel).await, Some(started / 1000));
        mgr.backfill_missed(&rb, now_ms(), cursor(&channel).await).await.unwrap();
        assert_eq!(said(), ["while it was down"]);
        let read_to = cursor(&channel).await.unwrap();
        assert!(read_to > started / 1000);

        // One dated ahead goes out in its time, but nothing waits for that.
        let early = Keys::generate();
        let ahead = SendChat { ms: Some(now_ms() + 60_000), ..SendChat::message(&early, "ahead") };
        client.send_chat(&channel, ahead).await.unwrap();
        client.send_chat(&channel, SendChat::message(&Keys::generate(), "after it")).await.unwrap();
        tokio::time::timeout(Duration::from_secs(20), mgr.backfill_missed(&rb, now_ms(), Some(read_to))).await.expect("waits for no one").unwrap();
        assert_eq!(said(), ["while it was down", "after it"]);

        // Posts to a restricted channel come at its writers' own addresses. One of them may
        // be dated ahead.
        let writer = Keys::generate().public_key();
        let elsewhere = channel.clone();
        channel.writers.push(concord::community::WriterStream { epoch: 0, pk: writer });
        mgr.store.cursor_set(&membership.community_id, &writer.to_hex(), read_to + 3_600).await.unwrap();
        let read_to = cursor(&elsewhere).await.unwrap();
        assert!((read_to..=now_ms() / 1000).contains(&cursor(&channel).await.unwrap()));

        // One stopped meanwhile posts nothing more, and leaves it to its next start.
        tokio::time::sleep(Duration::from_millis(1_100)).await;
        client.send_chat(&elsewhere, SendChat::message(&Keys::generate(), "as it stopped")).await.unwrap();
        let router = rb.router().unwrap();
        rb.halt();
        mgr.backfill_missed(&rb, now_ms(), Some(read_to)).await.unwrap();
        let (missed, _) = client.backfill_channel(&elsewhere, read_to, 500).await.unwrap();
        let unsaid = missed.iter().find(|chat| chat.content() == "as it stopped").unwrap();
        assert!(router.on_concord_chat(unsaid, &rb.link).await.unwrap().is_empty(), "nor does what waited its turn");
        assert_eq!((said().len(), cursor(&elsewhere).await), (2, Some(read_to)));

        pool.get().await.unwrap().execute("DELETE FROM cursors WHERE community_id = $1", &[&membership.community_id]).await.unwrap();
    }

    #[tokio::test]
    async fn live_chat_moves_the_cursor_only_once_the_bridge_has_caught_up() {
        let Some(pool) = test_pool().await else { return };
        let mgr = BridgeManager::new(pool.clone(), env());
        let discord = Arc::new(Posted::default());
        let rb = running(&mgr, "test", discord.clone()).await;
        let (channel, community_id) = (rb.channel(), rb.link.community_id.clone());
        let cursor = async || mgr.store.cursor_get(&community_id, &channel).await.unwrap();
        let said = async |text: &str| {
            rb.client.send_chat(&channel, SendChat::message(&Keys::generate(), text)).await.unwrap();
            while lock(&discord.0).last().is_none_or(|last| last != text) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        mgr.attach_chat(&rb, &channel);
        said("before").await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(cursor().await, None);

        let live_from_ms = now_ms() - 30_000;
        mgr.backfill_missed(&rb, live_from_ms, None).await.unwrap();
        assert_eq!(cursor().await, Some(live_from_ms / 1000));
        said("after").await;
        let moved = async {
            while cursor().await == Some(live_from_ms / 1000) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), moved).await.expect("its cursor moves");

        pool.get().await.unwrap().execute("DELETE FROM cursors WHERE community_id = $1", &[&community_id]).await.unwrap();
    }

    #[tokio::test]
    async fn a_catch_up_goes_on_from_before_the_start_and_from_after_the_link() {
        let Some(pool) = test_pool().await else { return };
        let mgr = BridgeManager::new(pool.clone(), env());
        let guild = format!("7{}", std::process::id());
        let community_id = format!("test-anchor-{guild}");
        let id = insert_bridge(&pool, &guild, &format!("{guild}1"), "active").await;
        let link = ChannelLink {
            discord_guild_id: guild.clone(),
            discord_channel_id: format!("{guild}1"),
            community_id: community_id.clone(),
            concord_channel_id_hex: "aa".repeat(32),
            enabled: true,
        };
        let db = pool.get().await.unwrap();
        let mirrored = async |message: u32, minutes_ago: i32| {
            db.execute(
                "INSERT INTO messages (discord_message_id, discord_channel_id, concord_rumor_id, concord_channel_id, community_id, origin, author_ref, created_at)
                 VALUES ($1, $2, $1, $3, $4, 'discord', '1', now() - make_interval(mins => $5))",
                &[&format!("{guild}{message}"), &link.discord_channel_id, &link.concord_channel_id_hex, &community_id, &minutes_ago],
            )
            .await
            .unwrap();
        };
        // The bridge started ten minutes ago.
        let live_from = now_ms() - 10 * 60_000;
        let anchor = async || mgr.discord_anchor(&id, &link, live_from).await.unwrap().and_then(|at| Some(at.strip_prefix(&guild)?.to_owned()));

        // One that was never live has missed nothing, nor is it owed what another mirrored
        // before it, as when the channel is linked again.
        mirrored(100, 180).await;
        assert_eq!(anchor().await, None);
        db.execute("UPDATE bridges SET announced_at = now() - interval '2 hours' WHERE bridge_id = ($1::text)::uuid", &[&id]).await.unwrap();
        assert_eq!(anchor().await, None);
        // What came since the start is live, and newer than all that was missed.
        mirrored(200, 60).await;
        mirrored(400, 5).await;
        assert_eq!(anchor().await.as_deref(), Some("200"));
        // One before it had read further than it mirrored.
        db.execute("UPDATE bridges SET options = jsonb_build_object('discordCaughtUpTo', $2::text) WHERE bridge_id = ($1::text)::uuid", &[&id, &format!("{guild}300")])
            .await
            .unwrap();
        assert_eq!(anchor().await.as_deref(), Some("300"));

        // The same on the Armada side.
        let key = concord::derive::GroupKey::from_secret(Keys::generate().secret_key().clone());
        let channel = ChannelView {
            id_hex: link.concord_channel_id_hex.clone(),
            name: "general".into(),
            private: false,
            forum: false,
            category: None,
            position: None,
            rank: None,
            category_id: None,
            view: None,
            streams: vec![concord::community::ChannelStream { epoch: 0, key, retired_at: None }],
            views: vec![],
            writers: vec![],
            public_until: None,
        };
        let went_live: i64 = db.query_one("SELECT floor(extract(epoch FROM announced_at))::bigint FROM bridges WHERE bridge_id = ($1::text)::uuid", &[&id]).await.unwrap().get(0);
        let read_to = async |at: u64| mgr.store.cursor_set(&community_id, &channel.current().key.pk_hex(), at).await.unwrap();
        let unread_from = async || mgr.unread_from(&id, &community_id, &channel).await.unwrap();
        assert_eq!(unread_from().await, None, "never read");
        read_to(went_live as u64 - 3_600).await;
        assert_eq!(unread_from().await, Some(went_live as u64));
        read_to(went_live as u64 + 3_600).await;
        assert_eq!(unread_from().await, Some(went_live as u64 + 3_600 - 60), "a little is read again");
        db.execute("UPDATE bridges SET announced_at = NULL WHERE bridge_id = ($1::text)::uuid", &[&id]).await.unwrap();
        assert_eq!(unread_from().await, None);

        for (table, key) in [("messages", "community_id"), ("cursors", "community_id"), ("bridges", "discord_guild_id")] {
            let of = if table == "bridges" { &guild } else { &community_id };
            db.execute(&format!("DELETE FROM {table} WHERE {key} = $1"), &[of]).await.unwrap();
        }
    }

    #[test]
    fn confirm_code_matches_only_the_whole_command() {
        assert_eq!(&CONFIRM_RE.captures("/bridge confirm 0a1B2c3D").unwrap()[1], "0a1B2c3D");
        assert!(CONFIRM_RE.captures("/bridge confirm 0a1b2c3d please").is_none());
        assert!(CONFIRM_RE.captures("say /bridge confirm 0a1b2c3d").is_none());
    }

    #[test]
    fn backoff_stays_within_half_to_full_cap() {
        for attempt in 0..10 {
            let d = jittered(START_RETRY_BASE, START_RETRY_MAX, attempt);
            let cap = (START_RETRY_BASE * 2u32.pow(attempt.min(6))).min(START_RETRY_MAX);
            assert!(d >= cap / 2 && d <= cap, "{attempt}: {d:?}");
        }
    }
}
