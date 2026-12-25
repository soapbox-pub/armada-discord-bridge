//! Server importer: snapshot a Discord guild, preview the mapping, then mint a
//! brand-new Armada community and publish its control-plane editions —
//! metadata, channels, roles, a public invite — and wire live bridges for the
//! selected text channels.
//!
//! Ownership: the USER's real Nostr key is the community owner (position 0,
//! baked into the community_id). The genesis authority chain is owner-signed in
//! the browser (the key never leaves the client): the owner signs the stock
//! Admin role, a grant handing that role to the portal's OPERATIONAL key, their
//! invite registry, and their guestbook join. The operational key then
//! publishes everything else citing that grant (`vac`), and the owner can
//! revoke it from Armada at any time.
//!
//! Every publish step checkpoints into the plan jsonb, so a crashed or failed
//! import resumes idempotently; a duplicate v1 edition is harmless.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use anyhow::{Context, bail};
use async_trait::async_trait;
use bridge::blossom::BlobPort;
use bridge::client::now_ms;
use bridge::markup::discord_emoji_url;
use bridge::relays::{Hub, RelayLike};
use bridge::router::BridgeRouter;
use bridge::types::ChannelLink;
use concord::community::{Membership, RootVerdict};
use concord::control::{
    build_channel_edition, build_grant_edition, build_metadata_edition, build_registry_edition, build_role_edition, cap_relays,
    seal_edition, with_channel_category, with_channel_position, FoldedControl, ImagePointer,
};
use concord::derive::{edition_binding, everyone_locator, grant_locator};
use concord::edition::{Citation, EditionMeta, build_edition_rumor, marked_edition_hash};
use concord::invite::{InviteBundle, build_bundle_event, build_invite_url, inbox_relays_from, invite_delivery_relays, mint_token, parse_invite_link, stock_relays};
use concord::kinds::{self, Plane};
use concord::roles::{MemberGrant, Role, RoleScope};
use concord::stream::{StreamKey, WrapOptions, seal_and_wrap, wrap_seal};
use concord::{hex32, random32, to_hex};
use deadpool_postgres::Pool;
use futures_util::future::BoxFuture;
use nostr::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::discord_rest::{DiscordRest, RestMessage, bot_install_url};
use crate::history::{Copied, copy_discord_message, newest_messages};
use crate::import_plan::{
    ALL_MAPPED, ChannelKind, EventTemplate, HISTORY_MESSAGE_CAP, ImportPlan, OwnerSignPurpose, OwnerSignTemplate, PlannedChannel, PlannedEmoji,
    PlannedOverwrite, PlannedTarget, PrivatePackTemplate, SignedSeal, build_import_plan,
};
use crate::manager::{BRIDGE_COLUMNS, BridgeManager, BridgeRow, ChannelNotFound};
use crate::relay_guard::assert_public_relays;
use crate::seal::{seal, unseal};

/// Namespace for the Discord facts Concord has no field for (channel topic,
/// the originating channel type). Ours, not `armada.*`: CORD-02 §6 makes an
/// unknown custom member something every editor round-trips, so squatting on
/// another project's namespace would collide the day they define it.
pub const DISCORD_IMPORT_METADATA_KEY: &str = "discord.import";

/// The Armada client's stock blob host, used when BLOSSOM_SERVER is unset.
const DEFAULT_BLOSSOM: &str = "https://blossom.ditto.pub";

/// How recently an interrupted import must have progressed to auto-resume.
const RESUME_WINDOW: Duration = Duration::from_secs(24 * 60 * 60);

/// Largest icon/banner we bother rehosting.
const MAX_ASSET_BYTES: usize = 8 * 1024 * 1024;

pub const IMPORT_COLUMNS: &str = "import_id::text AS import_id, owner_discord_id, discord_guild_id, discord_guild_name, status, \
     status_detail, plan, history_progress, owner_sk_sealed, community_sealed, community_id, invite_url_sealed, link_signer_sk_sealed, updated_at, owner_staff_key_at, \
     owner_anchored_at";

#[derive(Clone, Debug)]
pub struct ImportRow {
    pub import_id: String,
    pub owner_discord_id: String,
    pub discord_guild_id: String,
    pub discord_guild_name: Option<String>,
    pub status: String,
    pub status_detail: Option<String>,
    pub plan: ImportPlan,
    pub owner_sk_sealed: Option<Vec<u8>>,
    pub community_sealed: Option<Vec<u8>>,
    pub community_id: Option<String>,
    pub invite_url_sealed: Option<Vec<u8>>,
    pub link_signer_sk_sealed: Option<Vec<u8>>,
    pub updated_at: SystemTime,
    /// When the owner's staff-key Grant landed (see `deliver_staff_key`).
    pub owner_staff_key_at: Option<SystemTime>,
    /// When the owner's metadata edition landed, or was found (see `deliver_anchor`).
    pub owner_anchored_at: Option<SystemTime>,
}

impl ImportRow {
    /// Whether the owner still lacks the staff write key, and can be handed it.
    ///
    /// Only a Roles v2 import owes it: a legacy one's pipeline delivers it in a
    /// Grant the op key signs (`publish_editions` step 1b). Only after confirm:
    /// before that no community exists for the key to open.
    pub fn staff_key_owed(&self) -> bool {
        let cp = &self.plan.checkpoints;
        cp.ranked && cp.owner_signed_seals.is_some() && self.owner_staff_key_at.is_none()
    }

    /// Whether the owner still owes their community its anchor: a metadata
    /// edition of their own on the genesis Control Plane, by which a joining
    /// client authenticates an invite's root (CORD-05 §1). Imports confirmed
    /// before the owner signed genesis metadata (9164043) hold only the op
    /// key's, so Vector, the Matrix bridge and Armada refuse to join them
    /// through a link. Only once the op's metadata is up: the owner's chains
    /// onto it.
    pub fn anchor_owed(&self) -> bool {
        let cp = &self.plan.checkpoints;
        cp.owner_signed_seals.is_some() && cp.owner_metadata_hash_hex.is_none() && cp.metadata_published_at.is_some() && self.owner_anchored_at.is_none()
    }
}

impl ImportRow {
    fn from_row(r: &tokio_postgres::Row) -> anyhow::Result<ImportRow> {
        let mut plan: ImportPlan = serde_json::from_value(r.get("plan")).context("import plan does not parse")?;
        overlay_progress(&mut plan, &r.get("history_progress"));
        Ok(ImportRow {
            import_id: r.get("import_id"),
            owner_discord_id: r.get("owner_discord_id"),
            discord_guild_id: r.get("discord_guild_id"),
            discord_guild_name: r.get("discord_guild_name"),
            status: r.get("status"),
            status_detail: r.get("status_detail"),
            plan,
            owner_sk_sealed: r.get("owner_sk_sealed"),
            community_sealed: r.get("community_sealed"),
            community_id: r.get("community_id"),
            invite_url_sealed: r.get("invite_url_sealed"),
            link_signer_sk_sealed: r.get("link_signer_sk_sealed"),
            updated_at: r.get("updated_at"),
            owner_staff_key_at: r.get("owner_staff_key_at"),
            owner_anchored_at: r.get("owner_anchored_at"),
        })
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelToggle {
    pub discord_id: String,
    pub selected: Option<bool>,
    pub bridge: Option<bool>,
    pub history: Option<bool>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrepareBody {
    /// The user's Armada account (npub or 64-hex): the community OWNER.
    pub owner_npub: Option<String>,
    /// Community relay set; defaults to IMPORT_DEFAULT_RELAYS, then stock.
    pub relays: Option<Vec<String>>,
    pub channels: Option<Vec<ChannelToggle>>,
    /// The community's owner salt, 64-hex, from the owner's own client: the id
    /// it commits to is then one the client knows is new, so the founding
    /// editions it signs bind to no Community it already has.
    pub owner_salt: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfirmBody {
    /// The owner-signed seals, in the same order as the prepared templates.
    pub signed_events: Option<Vec<SignedSeal>>,
    /// Ignored: the owner's own client publishes the packs `prepare` offers, to
    /// the owner's own relays. Published here, an owner-signed event went out on
    /// the community's relays beside its import, tying the owner to it.
    #[allow(dead_code)]
    pub emoji_packs: Option<Vec<SignedSeal>>,
}

/// What the owner's browser signs to launch an import.
#[derive(Debug)]
pub struct Prepared {
    pub owner: String,
    pub templates: Vec<OwnerSignTemplate>,
    pub emoji_packs: Vec<PrivatePackTemplate>,
    /// The community root, the owner's own: their client opens the Guestbook Join
    /// it is asked to sign with it, so what it signs is a Join and nothing else.
    pub community_root: String,
}

/// Emoji per private pack. Discord's own cap per kind, still or animated, and
/// under a relay's 64 KiB event limit once NIP-44 has padded and base64'd it.
const EMOJI_PER_PACK: usize = 250;

/// The guild's custom emoji as the owner's private packs (armada's
/// `privatePackIdentifier`, `emojiPackName`): one pack, or still and animated
/// apart past [`EMOJI_PER_PACK`]. Each `d` is random, as it is all that shows.
fn private_emoji_packs(plan: &ImportPlan, created_at: u64) -> Vec<PrivatePackTemplate> {
    let name = &plan.community_name;
    let groups: Vec<(String, Vec<&PlannedEmoji>)> = if plan.emojis.len() <= EMOJI_PER_PACK {
        vec![(format!("{name} emoji"), plan.emojis.iter().collect())]
    } else {
        let (animated, still): (Vec<&PlannedEmoji>, Vec<&PlannedEmoji>) = plan.emojis.iter().partition(|e| e.animated);
        vec![(format!("{name} emoji"), still), (format!("{name} animated emoji"), animated)]
    };
    let mut packs = Vec::new();
    for (title, emojis) in groups {
        let chunks: Vec<&[&PlannedEmoji]> = emojis.chunks(EMOJI_PER_PACK).collect();
        for (i, chunk) in chunks.iter().enumerate() {
            let title = if chunks.len() > 1 { format!("{title} ({})", i + 1) } else { title.clone() };
            let mut private_tags = vec![vec!["title".to_owned(), title.clone()], vec!["name".to_owned(), title]];
            if let Some(icon) = &plan.guild.icon_url {
                private_tags.push(vec!["image".to_owned(), icon.clone()]);
                private_tags.push(vec!["picture".to_owned(), icon.clone()]);
            }
            private_tags.extend(chunk.iter().map(|e| vec!["emoji".to_owned(), e.name.clone(), discord_emoji_url(&e.id, e.animated)]));
            let identifier = format!("pack-{}", hex::encode(&random32()[..6]));
            packs.push(PrivatePackTemplate {
                template: EventTemplate { kind: 30030, content: String::new(), tags: vec![vec!["d".to_owned(), identifier]], created_at },
                private_tags,
            });
        }
    }
    packs
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StaffKeyBody {
    /// The staff write key, NIP-44'd by the owner's signer to the owner.
    pub control_wrap: String,
    /// The owner-signed Grant seal; absent when asking for its template.
    pub signed: Option<SignedSeal>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AnchorBody {
    /// The owner-signed metadata seal; absent when asking for its template.
    pub signed: Option<SignedSeal>,
}

pub enum Preview {
    NotPresent { install_url: String },
    Ready { import_id: String, plan: Box<ImportPlan>, default_relays: Vec<String> },
}

/// npub1… or bare 64-hex -> lowercase hex; `None` when unparseable.
pub fn parse_admin_pubkey(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if concord::is_hex64(trimmed) {
        return Some(trimmed.to_lowercase());
    }
    PublicKey::from_bech32(trimmed).ok().map(|pk| pk.to_hex())
}

/// The community identity and access secrets sealed into `community_sealed`.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct CommunitySecrets {
    owner_salt: String,
    community_root: String,
    /// The staff write key (CORD-02 §2). The op key is the only staff member
    /// the portal publishes as, so this is what lets it reach the Control Plane
    /// at all. Absent on rows sealed before the split: legacy communities whose
    /// plane is keyed by `community_root` alone until a Refounding mints the pair.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    control_root: Option<String>,
}

/// What the importer needs from the bridge runtime: a trait so its pipeline
/// tests run without a gateway.
#[async_trait]
pub trait BridgeHost: Send + Sync {
    async fn provision_imported(&self, row: &BridgeRow, own_bot: bool) -> anyhow::Result<BridgeRow>;
    async fn start_imported(&self, row: &BridgeRow) -> anyhow::Result<()>;
    /// Go on trying to start a bridge that [`BridgeHost::start_imported`] couldn't.
    fn start_later(&self, bridge_id: &str);
    async fn resync_for(&self, discord_channel_id: &str) -> anyhow::Result<()>;
    fn channel_known(&self, discord_channel_id: &str, concord_channel_id_hex: &str) -> bool;
    fn router_for(&self, discord_channel_id: &str) -> Option<(Arc<BridgeRouter>, ChannelLink)>;
}

#[async_trait]
impl BridgeHost for BridgeManager {
    async fn provision_imported(&self, row: &BridgeRow, own_bot: bool) -> anyhow::Result<BridgeRow> {
        BridgeManager::provision_imported(self, row, own_bot).await
    }
    async fn start_imported(&self, row: &BridgeRow) -> anyhow::Result<()> {
        BridgeManager::start_imported(self, row).await
    }
    fn start_later(&self, bridge_id: &str) {
        BridgeManager::start_later(self, bridge_id)
    }
    async fn resync_for(&self, discord_channel_id: &str) -> anyhow::Result<()> {
        BridgeManager::resync_for(self, discord_channel_id).await
    }
    fn channel_known(&self, d: &str, c: &str) -> bool {
        BridgeManager::channel_known(self, d, c)
    }
    fn router_for(&self, d: &str) -> Option<(Arc<BridgeRouter>, ChannelLink)> {
        BridgeManager::router_for(self, d)
    }
}

pub type RelayFactory = Arc<dyn Fn(Vec<String>) -> Arc<dyn RelayLike> + Send + Sync>;
pub type HistoryFetch = Arc<dyn Fn(String, Option<String>) -> BoxFuture<'static, anyhow::Result<Option<Vec<RestMessage>>>> + Send + Sync>;
pub type RelayVetter = Arc<dyn Fn(Vec<String>) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>;

/// The importer's outside world. Production wires real relays, Discord REST
/// and the relay guard; tests swap in an in-memory wire.
#[derive(Clone)]
pub struct ImporterIo {
    pub relays: RelayFactory,
    pub history: HistoryFetch,
    /// Vets user-typed relay hosts. The guard refuses a name it cannot
    /// resolve, which is right in production and would make every fixture
    /// relay a DNS lookup in tests.
    pub vet_relays: RelayVetter,
    /// How long to wait between a publish and re-checking it became readable.
    pub publish_retry: Duration,
    /// Where guild icons and banners are rehosted.
    pub blobs: Arc<dyn BlobPort>,
}

impl ImporterIo {
    pub fn production(bot_token: String, blossom_server: &str) -> anyhow::Result<ImporterIo> {
        let rest = DiscordRest::new();
        let servers = bridge::blossom::blossom_servers(if blossom_server.is_empty() { DEFAULT_BLOSSOM } else { blossom_server });
        Ok(ImporterIo {
            relays: Arc::new(|urls| Arc::new(Hub::new(Keys::generate()).relays(urls)) as Arc<dyn RelayLike>),
            history: Arc::new(move |channel, before| {
                let (rest, token) = (rest.clone(), bot_token.clone());
                Box::pin(async move { rest.bot_channel_messages_before(&token, &channel, before.as_deref(), 100).await })
            }),
            vet_relays: Arc::new(|relays| Box::pin(async move { assert_public_relays(&relays).await })),
            publish_retry: Duration::from_millis(1500),
            blobs: Arc::new(bridge::blossom::BlossomStore::new(servers)?),
        })
    }
}

pub struct Importer {
    pool: Pool,
    env: crate::env::PortalEnv,
    host: Arc<dyn BridgeHost>,
    io: ImporterIo,
    rest: DiscordRest,
    /// Imports with a pipeline running in this process.
    running: Mutex<HashSet<String>>,
    /// History messages published by this process, for throughput.
    history_published: std::sync::atomic::AtomicU64,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn plan_json(plan: &ImportPlan) -> Value {
    serde_json::to_value(plan).expect("plans always serialize")
}

/// Apply `imports.history_progress` checkpoints, which are newer than the
/// plan for their channels (see migration 018).
fn overlay_progress(plan: &mut ImportPlan, progress: &Value) {
    let Some(progress) = progress.as_object() else { return };
    for c in plan.channels.iter_mut() {
        let Some(p) = progress.get(&c.discord_id) else { continue };
        if let Some(n) = p["imported"].as_u64() {
            c.history_imported = Some(n);
        }
        if let Some(cursor) = p["cursor"].as_str() {
            c.history_cursor = Some(cursor.to_owned());
        }
    }
}

impl Importer {
    pub fn new(pool: Pool, env: crate::env::PortalEnv, host: Arc<dyn BridgeHost>, io: ImporterIo) -> Arc<Importer> {
        Arc::new(Importer { pool, env, host, io, rest: DiscordRest::new(), running: Mutex::default(), history_published: Default::default() })
    }

    pub fn active_count(&self) -> usize {
        lock(&self.running).len()
    }

    pub fn history_published(&self) -> u64 {
        self.history_published.load(std::sync::atomic::Ordering::Relaxed)
    }

    async fn row(&self, import_id: &str, owner: Option<&str>) -> anyhow::Result<Option<ImportRow>> {
        let db = self.pool.get().await?;
        let row = match owner {
            Some(owner) => {
                let sql = format!("SELECT {IMPORT_COLUMNS} FROM imports WHERE import_id = ($1::text)::uuid AND owner_discord_id = $2");
                db.query_opt(&sql, &[&import_id, &owner]).await?
            }
            None => db.query_opt(&format!("SELECT {IMPORT_COLUMNS} FROM imports WHERE import_id = ($1::text)::uuid"), &[&import_id]).await?,
        };
        row.as_ref().map(ImportRow::from_row).transpose()
    }

    async fn set_status(&self, import_id: &str, status: &str, detail: Option<&str>) -> anyhow::Result<()> {
        self.pool
            .get()
            .await?
            .execute(
                "UPDATE imports SET status = $2, status_detail = $3, updated_at = now() WHERE import_id = ($1::text)::uuid",
                &[&import_id, &status, &detail],
            )
            .await?;
        Ok(())
    }

    async fn save_plan(&self, import_id: &str, plan: &ImportPlan) -> anyhow::Result<()> {
        self.pool
            .get()
            .await?
            .execute(
                "UPDATE imports SET plan = $2, history_progress = '{}', updated_at = now() WHERE import_id = ($1::text)::uuid",
                &[&import_id, &plan_json(plan)],
            )
            .await?;
        Ok(())
    }

    /// Checkpoint one channel's history progress without rewriting the plan,
    /// which can be ~150KB for a large guild.
    async fn save_progress(&self, import_id: &str, discord_id: &str, imported: u64, cursor: &str) -> anyhow::Result<()> {
        let entry = json!({ discord_id: { "imported": imported, "cursor": cursor } });
        self.pool
            .get()
            .await?
            .execute(
                "UPDATE imports SET history_progress = history_progress || $2, updated_at = now() WHERE import_id = ($1::text)::uuid",
                &[&import_id, &entry],
            )
            .await?;
        Ok(())
    }

    /// Snapshot the guild and store a previewed plan.
    pub async fn preview(&self, owner_discord_id: &str, guild_id: &str) -> anyhow::Result<Preview> {
        let token = &self.env.discord_bot_token;
        if token.is_empty() {
            bail!("bot token not configured");
        }
        let Some(snapshot) = self.rest.bot_guild_snapshot(token, guild_id).await? else {
            return Ok(Preview::NotPresent { install_url: bot_install_url(&self.env.discord_client_id, guild_id) });
        };
        let mut plan = build_import_plan(&snapshot);
        // Pre-flight Manage Webhooks in every live-bridgeable channel so the
        // review screen can warn before wiring. Sequential, to stay gentle on
        // the rate limiter.
        for channel in plan.channels.iter_mut().filter(|c| c.bridgeable) {
            if !self.rest.bot_can_manage_webhooks(token, &channel.discord_id).await.unwrap_or(true) {
                channel.bot_missing_webhook = Some(true);
            }
        }
        let row = self
            .pool
            .get()
            .await?
            .query_one(
                "INSERT INTO imports (owner_discord_id, discord_guild_id, discord_guild_name, plan) VALUES ($1, $2, $3, $4)
                 RETURNING import_id::text",
                &[&owner_discord_id, &guild_id, &snapshot.guild.name, &plan_json(&plan)],
            )
            .await?;
        let default_relays = if self.env.import_relays.is_empty() { stock_relays() } else { self.env.import_relays.clone() };
        Ok(Preview::Ready { import_id: row.get(0), plan: Box::new(plan), default_relays })
    }

    /// The row, with its invite URL once the import is done.
    pub async fn get(&self, import_id: &str, owner_discord_id: &str) -> anyhow::Result<Option<(ImportRow, Option<String>)>> {
        let Some(row) = self.row(import_id, Some(owner_discord_id)).await? else { return Ok(None) };
        let invite = match (&row.status[..], &row.invite_url_sealed) {
            ("done", Some(sealed)) => Some(unseal(&self.env.seal_key_hex, sealed)?),
            _ => None,
        };
        Ok(Some((row, invite)))
    }

    /// Apply the user's selections, mint the community under THEIR key, and
    /// return the seal templates the owner must sign in the browser.
    pub async fn prepare(&self, import_id: &str, owner_discord_id: &str, body: PrepareBody) -> anyhow::Result<Prepared> {
        let row = self.row(import_id, Some(owner_discord_id)).await?.context("no such import")?;
        if row.status != "previewed" && row.status != "awaiting_sigs" {
            bail!("import is {}, not previewed", row.status);
        }
        let owner = parse_admin_pubkey(body.owner_npub.as_deref().unwrap_or("")).context("connect your Armada account (npub) first")?;
        let owner_salt = body.owner_salt.as_deref().map(|s| hex32(s).context("ownerSalt must be 64 hex characters")).transpose()?;

        // One live community per guild. A second one would wire a parallel
        // bridge onto the same Discord channels and silently steal them from
        // the members who joined the first — the duplicate-community stranding
        // the Lynch import hit. A failed import recovers with retry or
        // rerun_history, which reuse the existing community.
        let live = self
            .pool
            .get()
            .await?
            .query_opt(
                "SELECT status FROM bridges WHERE discord_guild_id = $1 AND status IN ('active', 'pending_confirm')
                   AND community_id IS DISTINCT FROM $2 LIMIT 1",
                &[&row.discord_guild_id, &row.community_id],
            )
            .await?;
        if live.is_some() {
            bail!(
                "this Discord server is already bridged to an Armada community; retry or re-run history on the existing import instead of importing it again"
            );
        }

        let mut plan = row.plan;
        for toggle in body.channels.unwrap_or_default() {
            let Some(channel) = plan.channels.iter_mut().find(|c| c.discord_id == toggle.discord_id) else { continue };
            if let Some(selected) = toggle.selected {
                channel.selected = selected;
            }
            if let Some(bridge) = toggle.bridge {
                channel.bridge = bridge && channel.bridgeable;
            }
            if let Some(history) = toggle.history {
                channel.history = history && channel.bridgeable;
            }
            if !channel.selected {
                channel.bridge = false;
            }
            if !channel.bridge {
                channel.history = false;
            }
        }
        if !plan.channels.iter().any(|c| c.selected) {
            bail!("select at least one channel");
        }

        let requested: Vec<String> = body.relays.unwrap_or_default().into_iter().map(|r| r.trim().to_owned()).filter(|r| !r.is_empty()).collect();
        // Scheme AND host: a scheme-only check let `ws://127.0.0.1:6379/`
        // through, and the server opened a socket to it on the caller's behalf.
        (self.io.vet_relays)(requested.clone()).await?;
        plan.relays = cap_relays(if !requested.is_empty() {
            requested
        } else if !self.env.import_relays.is_empty() {
            self.env.import_relays.clone()
        } else {
            stock_relays()
        });

        // Mint under the USER's key. Re-preparing (e.g. a different account
        // reconnected) re-mints from scratch: nothing has been published.
        let op = Keys::generate();
        let community = match owner_salt {
            Some(salt) => Membership::genesis(&owner, &salt, &random32(), Some(&random32()), plan.relays.clone(), plan.community_name.clone(), now_ms()),
            None => Membership::mint(&plan.community_name, &owner, plan.relays.clone(), now_ms()),
        };
        if owner_salt.is_some() {
            // A salt the owner already used names a Community that already exists.
            let taken = self
                .pool
                .get()
                .await?
                .query_opt(
                    "SELECT 1 FROM imports WHERE community_id = $1 AND import_id <> ($2::text)::uuid
                     UNION ALL SELECT 1 FROM bridges WHERE community_id = $1 LIMIT 1",
                    &[&community.community_id, &import_id],
                )
                .await?;
            if taken.is_some() {
                bail!("that community already exists; start the import again");
            }
        }
        let cid = community.id();
        let k = self.env.seal_key_hex.clone();
        let sealed_secret = || anyhow::Ok(hex::encode(seal(&k, &to_hex(&random32()))?));
        for channel in plan.channels.iter_mut() {
            channel.channel_id_hex = channel.selected.then(|| to_hex(&random32()));
            // A Private Channel is born with an independent key (CORD-03 §1),
            // minted here so a resumed import republishes the SAME key instead
            // of forking the channel.
            if channel.selected && channel.is_private() {
                channel.key_sealed = Some(sealed_secret()?);
            }
            // A read-only channel's writer epoch 1 (CORD-03 §1): its address
            // secret and its certifier, minted once for the same reason.
            if channel.selected && channel.restricted {
                channel.writer_sealed = Some(sealed_secret()?);
                channel.certifier_sealed = Some(sealed_secret()?);
            }
        }
        for category in plan.categories.iter_mut() {
            category.category_id_hex = Some(to_hex(&random32()));
        }
        for role in plan.roles.iter_mut() {
            role.role_id_hex = Some(to_hex(&random32()));
        }
        let token = mint_token();
        let link = Keys::generate();
        let admin_role_id = to_hex(&random32());

        // The owner's genesis signatures, every edition MARKED (CORD-04 §1):
        // the switch to the ranked Roster, which only the owner can make; the
        // Admin Role; the op Grant; their invite registry; their guestbook join.
        let now = now_ms() / 1000;
        let binding = edition_binding(&cid);
        let v1 = EditionMeta { created_at: Some(now), ..EditionMeta::first(&owner, None) }.marked(&binding);
        // No Channel stood before the switch, so its legacy list is empty and an
        // unmarked Channel edition describes nothing here (CORD-04 §2).
        // Masked again here: a plan stored before the mask existed still
        // carries Discord's Create Invite (see `everyone_bits`).
        let everyone_rumor =
            build_edition_rumor(concord::roster::VSK_RANKED_ROLE, &everyone_locator(&cid), concord::roster::everyone_to_json(plan.everyone_permissions & !concord::roles::perm::STAFF, Some(&[])), &v1);
        // Every bit an import maps to: on the ranked Roster an op edition may
        // carry only bits the op holds through Roles above what it touches.
        let admin = concord::roles::Role {
            rank: plan.admin_rank.clone().or_else(|| concord::rank::spread(1).pop()),
            ..concord::roles::Role::new(&admin_role_id, "Admin", 1, ALL_MAPPED, RoleScope::Server)
        };
        let role_rumor = build_edition_rumor(
            concord::roster::VSK_RANKED_ROLE,
            &hex32(&admin_role_id).expect("minted hex"),
            concord::roster::ranked_role_to_json(&admin).context("the Admin Role needs a rank key")?,
            &v1,
        );
        // The Admin Role is staff, so the Grant owes the op the staff write key
        // (CORD-04 §3), wrapped under the owner↔op pairwise key. That key is one
        // ECDH either side computes, so the portal, holding the op's secret,
        // wraps it here for the owner to sign. The portal already holds the
        // secret it delivers; without the wrap the Grant breaks a MUST, and a
        // client reading the plane sees an op that is staff without the key.
        let control_root = community.control_root.as_deref().and_then(hex32).context("a fresh community holds its control root")?;
        let control_wrap = concord::rekey::seal_control_wrap(community.root_epoch, &control_root, op.secret_key(), &PublicKey::from_hex(&owner)?)?;
        let grant = MemberGrant { member: op.public_key().to_hex(), role_ids: vec![admin_role_id.clone()], control_wrap: Some(control_wrap) };
        let grant_rumor = build_grant_edition(&cid, &grant, &v1)?;
        // Genesis metadata, the owner's (CORD-02 §1). A joining client
        // authenticates the invite's root by finding the owner's metadata
        // edition at the community's own coordinate (CORD-05 §2), and Vector
        // refuses the join without one, so an op-signed metadata edition alone
        // left every imported community unjoinable from Vector. The icon and
        // banner aren't rehosted yet; the op's edition adds them on top.
        let genesis_metadata = Self::genesis_metadata(&community, &plan);
        let metadata_rumor = build_metadata_edition(&cid, &genesis_metadata, &v1)?;
        let metadata_hash = marked_edition_hash(&cid, 1, None, metadata_rumor.content.as_bytes(), &hex32(&owner).expect("owner is hex"));
        let registry_rumor = build_registry_edition(&cid, &owner, &[link.public_key().to_hex()], &v1)?;
        let join_rumor = concord::guestbook::join(&owner, now_ms(), None);
        let op_bytes = hex32(&op.public_key().to_hex()).expect("a pubkey is 32 bytes");
        let grant_hash =
            marked_edition_hash(&grant_locator(&cid, &op_bytes), 1, None, grant_rumor.content.as_bytes(), &hex32(&owner).expect("owner is hex"));

        let plaintext = |rumor: &concord::rumor::Rumor| EventTemplate { kind: kinds::SEAL_PLAINTEXT, content: rumor.to_json(), tags: vec![], created_at: rumor.created_at };
        let guestbook = community.current_guestbook_stream();
        let templates = vec![
            OwnerSignTemplate { purpose: OwnerSignPurpose::Metadata, template: plaintext(&metadata_rumor) },
            OwnerSignTemplate { purpose: OwnerSignPurpose::Everyone, template: plaintext(&everyone_rumor) },
            OwnerSignTemplate { purpose: OwnerSignPurpose::AdminRole, template: plaintext(&role_rumor) },
            OwnerSignTemplate { purpose: OwnerSignPurpose::OpGrant, template: plaintext(&grant_rumor) },
            OwnerSignTemplate { purpose: OwnerSignPurpose::InviteRegistry, template: plaintext(&registry_rumor) },
            OwnerSignTemplate {
                purpose: OwnerSignPurpose::OwnerJoin,
                template: EventTemplate {
                    kind: kinds::SEAL_ENCRYPTED,
                    content: concord::nip44::encrypt_str(&guestbook.conv_key, &join_rumor.to_json())?,
                    tags: vec![],
                    created_at: join_rumor.created_at,
                },
            },
        ];
        // The guild's emoji go to the owner privately, never into a public pack.
        let emoji_packs = if plan.emojis.is_empty() { Vec::new() } else { private_emoji_packs(&plan, now) };
        plan.checkpoints.ranked = true;
        let cp = &mut plan.checkpoints;
        cp.community_id_hex = Some(community.community_id.clone());
        cp.owner_pk_hex = Some(owner.clone());
        cp.op_pk_hex = Some(op.public_key().to_hex());
        cp.admin_role_id_hex = Some(admin_role_id);
        cp.invite_link_signer_pk = Some(link.public_key().to_hex());
        cp.grant_hash_hex = Some(to_hex(&grant_hash));
        cp.owner_metadata_hash_hex = Some(to_hex(&metadata_hash));
        cp.owner_templates = Some(templates.clone());
        cp.owner_emoji_pack_templates = (!emoji_packs.is_empty()).then(|| emoji_packs.iter().map(|p| p.template.clone()).collect());
        cp.owner_emoji_packs = None;

        let secrets = CommunitySecrets {
            owner_salt: community.owner_salt.clone(),
            community_root: community.root.clone(),
            // Without this the op key could never publish an edition after the
            // first reload (CORD-02 §2).
            control_root: community.control_root.clone(),
        };
        let invite_url = build_invite_url(&self.env.invite_base_url, &link.public_key(), &token, &community.relays)?;
        let k = &k;
        self.pool
            .get()
            .await?
            .execute(
                "UPDATE imports SET owner_sk_sealed = $2, community_sealed = $3, community_id = $4, invite_url_sealed = $5,
                   link_signer_sk_sealed = $6, plan = $7, history_progress = '{}', status = 'awaiting_sigs', status_detail = NULL, updated_at = now()
                 WHERE import_id = ($1::text)::uuid",
                &[
                    &import_id,
                    &seal(k, &op.secret_key().to_secret_hex())?,
                    &seal(k, &serde_json::to_string(&secrets)?)?,
                    &community.community_id,
                    &seal(k, &invite_url)?,
                    &seal(k, &link.secret_key().to_secret_hex())?,
                    &plan_json(&plan),
                ],
            )
            .await?;
        Ok(Prepared { owner, templates, emoji_packs, community_root: community.root.clone() })
    }

    /// Verify the owner's signatures against the prepared templates and launch.
    pub async fn confirm(self: &Arc<Self>, import_id: &str, owner_discord_id: &str, body: ConfirmBody) -> anyhow::Result<()> {
        let row = self.row(import_id, Some(owner_discord_id)).await?.context("no such import")?;
        if row.status != "awaiting_sigs" {
            bail!("import is {}, not awaiting signatures", row.status);
        }
        let mut plan = row.plan;
        let templates = plan.checkpoints.owner_templates.clone().unwrap_or_default();
        let signed = body.signed_events.unwrap_or_default();
        if signed.len() != templates.len() {
            bail!("expected {} signed events, got {}", templates.len(), signed.len());
        }
        let owner = plan.checkpoints.owner_pk_hex.clone().unwrap_or_default();
        for (i, (t, s)) in templates.iter().zip(&signed).enumerate() {
            let t = &t.template;
            if s.kind != t.kind || s.content != t.content || s.created_at != t.created_at || s.tags != t.tags {
                bail!("signed event {i} does not match the prepared template ({:?})", templates[i].purpose);
            }
            if s.pubkey != owner {
                bail!("signed event {i} is signed by the wrong key");
            }
            if seal_event(s).is_none() {
                bail!("signed event {i} has an invalid signature");
            }
        }
        plan.checkpoints.owner_signed_seals = Some(signed);
        plan.checkpoints.owner_emoji_packs = None;
        // Only onto the mint these were signed for: a prepare landing since the read
        // re-minted the community, op and secrets, which the read plan no longer matches.
        let minted = plan.checkpoints.grant_hash_hex.clone().unwrap_or_default();
        let updated = self
            .pool
            .get()
            .await?
            .execute(
                "UPDATE imports SET plan = $2, history_progress = '{}', status = 'publishing', status_detail = NULL, updated_at = now()
                 WHERE import_id = ($1::text)::uuid AND status = 'awaiting_sigs' AND plan->'checkpoints'->>'grantHashHex' = $3",
                &[&import_id, &plan_json(&plan), &minted],
            )
            .await?;
        if updated == 0 {
            bail!("the import was prepared again since; sign the new one");
        }
        self.launch(import_id);
        Ok(())
    }

    /// This Discord user's imports whose owner still lacks the staff write
    /// key, as `(import_id, community name)`, so the dashboard can say so: an
    /// owner who imported before the browser delivered it has no other way to
    /// learn why Armada won't let them change a setting.
    pub async fn staff_keys_owed(&self, owner_discord_id: &str) -> anyhow::Result<Vec<(String, String)>> {
        let rows = self
            .pool
            .get()
            .await?
            .query(
                &format!(
                    "SELECT {IMPORT_COLUMNS} FROM imports WHERE owner_discord_id = $1 AND owner_staff_key_at IS NULL
                       AND status NOT IN ('previewed', 'awaiting_sigs') ORDER BY updated_at DESC"
                ),
                &[&owner_discord_id],
            )
            .await?;
        let rows = rows.iter().filter_map(|r| ImportRow::from_row(r).ok());
        Ok(rows.filter(ImportRow::staff_key_owed).map(|r| (r.import_id, r.plan.community_name)).collect())
    }

    /// Step 1 of handing the owner the staff write key: the key, wrapped for
    /// the owner under the op↔owner pairwise key, for the browser to re-wrap.
    ///
    /// The owner of an imported community needs `control_root` to change any
    /// setting, and joins through the public invite, which carries only
    /// `control_pk`. On the ranked Roster the op key can't deliver it the way
    /// it does on the legacy one (step 1b): a Grant naming the owner stands
    /// only when the owner signs it (CORD-04 §3). So the owner signs it, and
    /// Armada's staff-key watch opens a Grant's wrap with the pairwise key
    /// between member and sealer, which for the owner's own Grant is the
    /// owner↔owner key: only the owner's signer can compute it, so the wrap has
    /// to be made in the browser.
    ///
    /// The secret travels here wrapped op→owner rather than in the clear, so a
    /// stolen Discord session (all this endpoint checks) yields ciphertext only
    /// the owner's key opens. Returns `(owner, op, wrap)`.
    pub async fn staff_key_offer(&self, import_id: &str, owner_discord_id: &str) -> anyhow::Result<(String, String, String)> {
        let row = self.row(import_id, Some(owner_discord_id)).await?.context("no such import")?;
        if !row.staff_key_owed() {
            bail!("this import owes no staff key");
        }
        let (community, op, _) = self.load(import_id).await?;
        let control_root = community.control_root.as_deref().and_then(hex32).context("the portal does not hold this community's control key")?;
        let owner = PublicKey::from_hex(&community.owner)?;
        let wrap = concord::rekey::seal_control_wrap(community.root_epoch, &control_root, op.secret_key(), &owner)?;
        Ok((community.owner, op.public_key().to_hex(), wrap))
    }

    /// Step 2: the owner's staff-key Grant around the browser's re-wrap, as a
    /// seal template to sign. Stateless: step 3 rebuilds it from the same inputs.
    pub async fn staff_key_template(&self, import_id: &str, owner_discord_id: &str, control_wrap: &str) -> anyhow::Result<EventTemplate> {
        let row = self.row(import_id, Some(owner_discord_id)).await?.context("no such import")?;
        if !row.staff_key_owed() {
            bail!("this import owes no staff key");
        }
        Self::owner_staff_grant(&row.plan, control_wrap, now_ms() / 1000)
    }

    /// Step 3: check the signed Grant against the template it must be, publish
    /// it to the Control Plane, and record that it landed.
    pub async fn deliver_staff_key(&self, import_id: &str, owner_discord_id: &str, control_wrap: &str, signed: &SignedSeal) -> anyhow::Result<()> {
        let row = self.row(import_id, Some(owner_discord_id)).await?.context("no such import")?;
        if !row.staff_key_owed() {
            bail!("this import owes no staff key");
        }
        // Step 2 stamped the template with the time it was asked for; a stamp
        // far from now is not one it issued.
        if signed.created_at.abs_diff(now_ms() / 1000) > 3600 {
            bail!("the staff-key grant is dated too far from now; sign it again");
        }
        let owner = row.plan.checkpoints.owner_pk_hex.clone().unwrap_or_default();
        let t = Self::owner_staff_grant(&row.plan, control_wrap, signed.created_at)?;
        if signed.kind != t.kind || signed.content != t.content || signed.tags != t.tags {
            bail!("the signed staff-key grant does not match its template");
        }
        if signed.pubkey != owner {
            bail!("the staff-key grant is signed by the wrong key");
        }
        let seal = seal_event(signed).context("the staff-key grant has an invalid signature")?;
        let (community, _, _) = self.load(import_id).await?;
        let control = community.control_write_stream().context("the portal does not hold this community's control key")?;
        let relays = (self.io.relays)(community.relays.clone());
        relays.register_auth_keys(stream_keys(&community.control_streams()));
        let wrap = wrap_seal(&seal, &control, WrapOptions::default())?;
        self.publish_verified(relays.as_ref(), &wrap, "the owner's staff-key grant").await?;
        self.pool
            .get()
            .await?
            .execute("UPDATE imports SET owner_staff_key_at = now() WHERE import_id = ($1::text)::uuid", &[&import_id])
            .await?;
        tracing::info!(import = %import_id, community = %community.community_id, "owner staff key delivered");
        Ok(())
    }

    /// The owner's own Grant, carrying the staff write key, as a seal template.
    ///
    /// CORD-04 §3 says a Grant naming the owner "carries no `control_wrap`,
    /// since the owner holds the `control_root` by right". That holds when the
    /// owner's client minted the community; here the portal minted it, so the
    /// owner holds it by right and in fact nowhere. The field is delivery, never
    /// authority (§2): a reader that skips it on an owner's Grant loses
    /// nothing, and Armada adopts it only after checking the secret derives to
    /// the community's `control_pk`. Nothing here changes what the fold admits.
    ///
    /// The Grant names the Admin Role because a Grant naming no standing Role
    /// is a strip, which never folds into the Roster, and Armada reads the wrap
    /// off the folded Roster. For the owner the Role is display only (§3).
    fn owner_staff_grant(plan: &ImportPlan, control_wrap: &str, created_at: u64) -> anyhow::Result<EventTemplate> {
        // The fold drops a wrap outside these bounds without a word (roles.rs
        // MAX_CONTROL_WRAP_CHARS), which would record a delivery that delivered
        // nothing. A NIP-44 wrap of 40 bytes is ~130 base64 characters.
        if control_wrap.is_empty() || control_wrap.len() > 1024 || base64::Engine::decode(&base64::engine::general_purpose::STANDARD, control_wrap).is_err() {
            bail!("the staff-key wrap is not a NIP-44 payload");
        }
        let cp = &plan.checkpoints;
        let owner = cp.owner_pk_hex.as_deref().context("import has no owner")?;
        let cid = cp.community_id_hex.as_deref().and_then(hex32).context("import has no community")?;
        let admin = cp.admin_role_id_hex.clone().context("import has no Admin Role")?;
        let binding = edition_binding(&cid);
        let meta = EditionMeta { created_at: Some(created_at), ..EditionMeta::first(owner, None) }.marked(&binding);
        let grant = MemberGrant { member: owner.to_owned(), role_ids: vec![admin], control_wrap: Some(control_wrap.to_owned()) };
        let rumor = build_grant_edition(&cid, &grant, &meta)?;
        Ok(EventTemplate { kind: kinds::SEAL_PLAINTEXT, content: rumor.to_json(), tags: vec![], created_at: rumor.created_at })
    }

    /// This Discord user's imports whose owner still owes the anchor, as
    /// `(import_id, community name, community id)`: the dashboard says so, and
    /// Armada finds the import behind the community its owner has open.
    pub async fn anchors_owed(&self, owner_discord_id: &str) -> anyhow::Result<Vec<(String, String, String)>> {
        let rows = self
            .pool
            .get()
            .await?
            .query(
                &format!(
                    "SELECT {IMPORT_COLUMNS} FROM imports WHERE owner_discord_id = $1 AND owner_anchored_at IS NULL
                       AND status NOT IN ('previewed', 'awaiting_sigs') ORDER BY updated_at DESC"
                ),
                &[&owner_discord_id],
            )
            .await?;
        let rows = rows.iter().filter_map(|r| ImportRow::from_row(r).ok());
        Ok(rows.filter(ImportRow::anchor_owed).map(|r| (r.import_id, r.plan.community_name, r.community_id.unwrap_or_default())).collect())
    }

    /// Step 1 of anchoring: the owner's metadata edition as a seal template to
    /// sign, or `None` when the genesis plane already holds one, which is
    /// recorded so the owner isn't asked again.
    ///
    /// The genesis plane is the one to anchor: it is what the import's own
    /// invite link hands a joiner, and so where their client authenticates
    /// the root. A later epoch's plane anchors by any owner-signed edition
    /// beside its metadata (CORD-05 §1), which an import's compaction carries.
    pub async fn anchor_template(&self, import_id: &str, owner_discord_id: &str) -> anyhow::Result<Option<EventTemplate>> {
        let row = self.row(import_id, Some(owner_discord_id)).await?.context("no such import")?;
        if !row.anchor_owed() {
            bail!("this import owes no anchor");
        }
        let reader = self.genesis_reader(import_id).await?;
        let folded = reader.sync_control().await?;
        match reader.root_verdict() {
            RootVerdict::Anchored => {
                self.mark_anchored(import_id).await?;
                Ok(None)
            }
            RootVerdict::Unread => bail!("the community's relays didn't answer; try again shortly"),
            RootVerdict::Forged => Ok(Some(Self::owner_anchor(&reader.community(), &folded, now_ms() / 1000)?)),
        }
    }

    /// Step 2: check the signed edition against the template it must be,
    /// publish it to the genesis Control Plane, and record that it landed.
    pub async fn deliver_anchor(&self, import_id: &str, owner_discord_id: &str, signed: &SignedSeal) -> anyhow::Result<()> {
        let row = self.row(import_id, Some(owner_discord_id)).await?.context("no such import")?;
        if !row.anchor_owed() {
            bail!("this import owes no anchor");
        }
        // Step 1 stamped the template with the time it was asked for; a stamp
        // far from now is not one it issued.
        if signed.created_at.abs_diff(now_ms() / 1000) > 3600 {
            bail!("the signed metadata is dated too far from now; sign it again");
        }
        let reader = self.genesis_reader(import_id).await?;
        let folded = reader.sync_control().await?;
        let community = reader.community();
        let t = Self::owner_anchor(&community, &folded, signed.created_at)?;
        if signed.kind != t.kind || signed.content != t.content || signed.tags != t.tags {
            bail!("the signed metadata doesn't match the community's as it stands; sign it again");
        }
        if signed.pubkey != community.owner {
            bail!("the metadata is signed by the wrong key");
        }
        let seal = seal_event(signed).context("the signed metadata has an invalid signature")?;
        let control = community.control_write_stream().context("the portal does not hold this community's control key")?;
        let relays = (self.io.relays)(community.relays.clone());
        relays.register_auth_keys(stream_keys(&community.control_streams()));
        let wrap = wrap_seal(&seal, &control, WrapOptions::default())?;
        self.publish_verified(relays.as_ref(), &wrap, "the owner's metadata edition").await?;
        self.mark_anchored(import_id).await?;
        tracing::info!(import = %import_id, community = %community.community_id, "owner anchored the community's root");
        Ok(())
    }

    /// The community at the genesis root this portal minted, read as the
    /// import's own invite link reads it.
    async fn genesis_reader(&self, import_id: &str) -> anyhow::Result<Arc<bridge::client::ConcordClient>> {
        let (genesis, op, _) = self.load(import_id).await?;
        let relays = (self.io.relays)(genesis.relays.clone());
        relays.register_auth_keys(stream_keys(&genesis.control_streams()));
        Ok(bridge::client::ConcordClient::new(genesis, relays, op))
    }

    async fn mark_anchored(&self, import_id: &str) -> anyhow::Result<()> {
        self.pool
            .get()
            .await?
            .execute("UPDATE imports SET owner_anchored_at = now() WHERE import_id = ($1::text)::uuid", &[&import_id])
            .await?;
        Ok(())
    }

    /// The owner's next version of the metadata head `f` holds, its content
    /// verbatim, as a seal template: nothing a member sees changes, and the
    /// plane gains the owner-signed metadata edition an invite's root is
    /// authenticated by. Marked where the Roster is ranked, as every edition
    /// there is (CORD-04 §1).
    fn owner_anchor(community: &Membership, f: &FoldedControl, created_at: u64) -> anyhow::Result<EventTemplate> {
        let cid = community.id();
        let cid_hex = to_hex(&cid);
        let unread = || anyhow::anyhow!("the community's metadata couldn't be read; try again shortly");
        let head = f.heads.get(&cid_hex).ok_or_else(unread)?;
        let current = f.head_editions.get(&cid_hex).ok_or_else(unread)?;
        let binding = edition_binding(&cid);
        let meta = EditionMeta { version: head.version + 1, prev: Some(&head.hash), created_at: Some(created_at), ..EditionMeta::first(&community.owner, None) };
        let meta = if f.ranked { meta.marked(&binding) } else { meta };
        let rumor = build_edition_rumor(kinds::VSK_METADATA, &cid, current.content.clone(), &meta);
        Ok(EventTemplate { kind: kinds::SEAL_PLAINTEXT, content: rumor.to_json(), tags: vec![], created_at: rumor.created_at })
    }
}

/// A browser-signed seal as an event, if its id and signature verify.
fn seal_event(s: &SignedSeal) -> Option<Event> {
    let event = Event::from_json(serde_json::to_string(s).ok()?).ok()?;
    event.verify().is_ok().then_some(event)
}

/// Rehost one Discord CDN image as a Concord encrypted-blob pointer (CORD-02
/// §6, Armada's WebCrypto layout): AES-256-GCM under a fresh key and 16-byte
/// nonce with the tag appended, the HOST stores ciphertext, and `hash` is the
/// SHA-256 of the PLAINTEXT so a swapped blob fails closed.
async fn rehost_encrypted_image(source: &str, blobs: &dyn BlobPort, uploader: &Keys) -> anyhow::Result<ImagePointer> {
    let (data, _) = blobs.download(source, MAX_ASSET_BYTES).await?;
    let (ciphertext, key) = concord::media::encrypt(&data);
    let uploaded = blobs.upload(&ciphertext, "application/octet-stream", uploader).await?;
    Ok(ImagePointer { url: uploaded.url, key: hex::encode(key.key), nonce: hex::encode(key.nonce), hash: hex::encode(Sha256::digest(&data)) })
}

fn stream_keys(streams: &[StreamKey]) -> Vec<Keys> {
    streams.iter().filter_map(|s| s.sk.clone().map(Keys::new)).collect()
}

impl Importer {
    /// Re-run a failed import from its checkpoints.
    pub async fn retry(self: &Arc<Self>, import_id: &str, owner_discord_id: &str) -> anyhow::Result<()> {
        let row = self.row(import_id, Some(owner_discord_id)).await?.context("no such import")?;
        if row.status != "failed" {
            bail!("import is {}, not failed", row.status);
        }
        if row.plan.checkpoints.owner_signed_seals.is_none() {
            bail!("import has no signatures; start over");
        }
        self.set_status(import_id, "publishing", None).await?;
        self.launch(import_id);
        Ok(())
    }

    /// Pick up imports a restart cut off mid-pipeline. Call once bridges are
    /// up: the wiring and history stages route through the live bridges.
    ///
    /// `launch` only ever ran from a request, so a process that died mid-import
    /// left the row in publishing/wiring/history for good — and `retry` refuses
    /// anything not `failed`, so the owner could not even restart it. A recent
    /// one is relaunched; an older one is marked failed with a detail saying
    /// why, since a history backfill starting weeks later on its own would be a
    /// surprise. Failed is retryable, so the choice stays the owner's.
    pub async fn resume_interrupted(self: &Arc<Self>) -> anyhow::Result<()> {
        let stranded = self
            .pool
            .get()
            .await?
            .query("SELECT import_id::text, updated_at FROM imports WHERE status IN ('minting', 'publishing', 'wiring', 'history')", &[])
            .await?;
        for row in stranded {
            let (id, updated_at): (String, SystemTime) = (row.get(0), row.get(1));
            if lock(&self.running).contains(&id) {
                continue;
            }
            if updated_at.elapsed().unwrap_or_default() <= RESUME_WINDOW {
                tracing::info!(import = %id, "resuming after restart");
                self.launch(&id);
                continue;
            }
            self.pool
                .get()
                .await?
                .execute(
                    "UPDATE imports SET status = 'failed',
                       status_detail = 'interrupted by a portal restart; retry to resume from where it stopped', updated_at = now()
                     WHERE import_id = ($1::text)::uuid AND status IN ('minting', 'publishing', 'wiring', 'history')",
                    &[&id],
                )
                .await?;
            tracing::warn!(import = %id, "stranded by a restart; marked failed (retryable)");
        }
        Ok(())
    }

    fn launch(self: &Arc<Self>, import_id: &str) {
        self.spawn_pipeline(import_id, false);
    }

    fn spawn_pipeline(self: &Arc<Self>, import_id: &str, history_only: bool) {
        if !lock(&self.running).insert(import_id.to_owned()) {
            return;
        }
        let (me, id) = (self.clone(), import_id.to_owned());
        tokio::spawn(async move {
            let result = if history_only { me.run_history_only(&id).await } else { me.run(&id).await };
            if let Err(error) = result {
                tracing::error!(import = %id, error = %format!("{error:#}"), "import failed");
                let _ = me.set_status(&id, "failed", Some(&format!("{error:#}"))).await;
            }
            lock(&me.running).remove(&id);
        });
    }

    async fn run(&self, import_id: &str) -> anyhow::Result<()> {
        let (community, op, mut plan) = self.load(import_id).await?;
        self.publish_editions(import_id, &community, &op, &mut plan).await?;
        self.wire_bridges(import_id, &community, &op, &mut plan).await?;
        self.import_history(import_id, &mut plan).await?;
        self.set_status(import_id, "done", None).await?;
        tracing::info!(import = %import_id, community = %community.community_id, "import done");
        Ok(())
    }

    /// Rebuild the community and operational key from the sealed genesis material.
    async fn load(&self, import_id: &str) -> anyhow::Result<(Membership, Keys, ImportPlan)> {
        let row = self.row(import_id, None).await?.context("import row vanished")?;
        let plan = row.plan;
        let cp = &plan.checkpoints;
        let (Some(op_sealed), Some(secrets_sealed), Some(cid), Some(owner)) =
            (&row.owner_sk_sealed, &row.community_sealed, &cp.community_id_hex, &cp.owner_pk_hex)
        else {
            bail!("import was never prepared");
        };
        let op = Keys::new(SecretKey::from_hex(&unseal(&self.env.seal_key_hex, op_sealed)?)?);
        let secrets: CommunitySecrets = serde_json::from_str(&unseal(&self.env.seal_key_hex, secrets_sealed)?)?;
        let b32 = |s: &str| hex32(s).context("sealed community secrets are malformed");
        let control_root = secrets.control_root.as_deref().map(b32).transpose()?;
        let community = Membership::genesis(
            owner,
            &b32(&secrets.owner_salt)?,
            &b32(&secrets.community_root)?,
            control_root.as_ref(),
            plan.relays.clone(),
            plan.community_name.clone(),
            0,
        );
        if &community.community_id != cid {
            bail!("sealed community secrets do not reproduce the checkpointed community id");
        }
        Ok((community, op, plan))
    }

    /// The citation every op-key action carries: the owner-signed grant.
    fn op_vac(community: &Membership, op: &Keys, plan: &ImportPlan) -> anyhow::Result<Citation> {
        let op_bytes = hex32(&op.public_key().to_hex()).expect("a pubkey is 32 bytes");
        let hash = plan.checkpoints.grant_hash_hex.as_deref().and_then(hex32).context("import has no grant hash")?;
        Ok(Citation { entity_id: grant_locator(&community.id(), &op_bytes), version: 1, edition_hash: hash })
    }

    /// Publish a durable event and DO NOT return until a relay hands it back.
    ///
    /// An any-accept publish reports success for a write that never persisted —
    /// a relay that ACKs then drops it, or propagation lag on the AUTH-gated
    /// community relays. The missing read-back is what let the importer mark
    /// channel editions (and the owner's control-key Grant) published when they
    /// never landed, minting bridge rows that point at a channel absent from
    /// every fold and leaving the owner unable to write the Control Plane.
    /// Erroring matches the bundle's semantics: `retry` resumes from the
    /// checkpoints, so a failed publish costs a retry, not a corrupt community.
    async fn publish_verified(&self, relays: &dyn RelayLike, event: &Event, label: &str) -> anyhow::Result<()> {
        // `authors` narrows nothing — the id fixes the author — but it is how
        // the pool knows which stream key to AUTH as on gated relays.
        let filter = Filter::new().id(event.id).author(event.pubkey);
        let landed = || async { relays.query(vec![filter.clone()]).await.is_ok_and(|e| !e.is_empty()) };
        // Check, then sleep: a relay that persists the write and answers for it
        // at once (the common case) costs a query, not a wall of waits.
        for _ in 0..5 {
            if landed().await {
                return Ok(());
            }
            let _ = relays.publish(event).await;
            if landed().await {
                return Ok(());
            }
            tokio::time::sleep(self.io.publish_retry).await;
        }
        bail!("{label} did not become readable on the community relays; retry the import")
    }

    fn owner_seal(plan: &ImportPlan, purpose: OwnerSignPurpose) -> anyhow::Result<Event> {
        let cp = &plan.checkpoints;
        let i = cp.owner_templates.iter().flatten().position(|t| t.purpose == purpose);
        let signed = i.and_then(|i| cp.owner_signed_seals.as_ref()?.get(i)).with_context(|| format!("missing owner signature for {purpose:?}"))?;
        seal_event(signed).with_context(|| format!("owner signature for {purpose:?} does not verify"))
    }

    /// Publish the owner's signed seals, then every op-key edition, then the invite.
    async fn publish_editions(&self, import_id: &str, community: &Membership, op: &Keys, plan: &mut ImportPlan) -> anyhow::Result<()> {
        self.set_status(import_id, "publishing", None).await?;
        let control = community.control_write_stream().context("the portal does not hold this community's control key")?;
        let guestbook = community.current_guestbook_stream();
        let relays = (self.io.relays)(community.relays.clone());
        relays.register_auth_keys([stream_keys(&community.control_streams()), stream_keys(&community.guestbook_streams())].concat());
        let relays = relays.as_ref();
        let cid = community.id();
        let vac = Self::op_vac(community, op, plan)?;
        let op_pk = op.public_key().to_hex();
        let op_v1 = EditionMeta::first(&op_pk, Some(&vac));

        // 1. The owner-signed authority chain, control plane first.
        let owner_steps = [
            (OwnerSignPurpose::Metadata, "genesis metadata edition"),
            (OwnerSignPurpose::Everyone, "the switch to ranked roles"),
            (OwnerSignPurpose::AdminRole, "admin role edition"),
            (OwnerSignPurpose::OpGrant, "operator grant edition"),
            (OwnerSignPurpose::InviteRegistry, "invite registry edition"),
            (OwnerSignPurpose::OwnerJoin, "owner join"),
        ];
        for (purpose, label) in owner_steps {
            let cp = &plan.checkpoints;
            // A legacy import was never asked to sign the switch.
            if purpose == OwnerSignPurpose::Everyone && !cp.ranked {
                continue;
            }
            // Nor, before the owner signed genesis metadata, that.
            if purpose == OwnerSignPurpose::Metadata && cp.owner_metadata_hash_hex.is_none() {
                continue;
            }
            let done = match purpose {
                OwnerSignPurpose::Metadata => cp.owner_metadata_published_at,
                OwnerSignPurpose::Everyone => cp.owner_everyone_published_at,
                OwnerSignPurpose::AdminRole => cp.owner_role_published_at,
                OwnerSignPurpose::OpGrant => cp.owner_grant_published_at,
                OwnerSignPurpose::InviteRegistry => cp.owner_registry_published_at,
                OwnerSignPurpose::OwnerJoin => cp.owner_join_published_at,
            };
            if done.is_some() {
                continue;
            }
            let target = if purpose == OwnerSignPurpose::OwnerJoin { &guestbook } else { &control };
            let wrap = wrap_seal(&Self::owner_seal(plan, purpose)?, target, WrapOptions::default())?;
            self.publish_verified(relays, &wrap, label).await?;
            let cp = &mut plan.checkpoints;
            let at = Some(now_ms());
            match purpose {
                OwnerSignPurpose::Metadata => cp.owner_metadata_published_at = at,
                OwnerSignPurpose::Everyone => cp.owner_everyone_published_at = at,
                OwnerSignPurpose::AdminRole => cp.owner_role_published_at = at,
                OwnerSignPurpose::OpGrant => cp.owner_grant_published_at = at,
                OwnerSignPurpose::InviteRegistry => cp.owner_registry_published_at = at,
                OwnerSignPurpose::OwnerJoin => cp.owner_join_published_at = at,
            }
            self.save_plan(import_id, plan).await?;
        }

        // 1b. Hand the OWNER the staff write key (CORD-04 §3). The portal
        // minted `control_root` server-side and the owner joins through the
        // public invite, which carries `control_pk` but never the secret — so
        // without this they could read the Control Plane and never write it,
        // not even to revoke the op grant this chain exists to make revocable.
        // The role set is EMPTY on purpose: the owner's authority is position 0
        // and never came from a grant. This edition delivers a key, claims nothing.
        //
        // On the ranked Roster no such Grant can stand: a Grant naming the owner
        // stands only when the owner signs it (CORD-04 §3), so one the op key
        // signed would only put an edition every reader refuses on the plane.
        // There the owner signs their own, from the browser, whenever they get
        // to it: see `staff_key_offer`.
        if !plan.checkpoints.ranked
            && plan.checkpoints.owner_control_key_published_at.is_none()
            && let Some(control_root) = community.control_root.as_deref().and_then(hex32)
        {
            let owner_pk = PublicKey::from_hex(&community.owner)?;
            let wrap = concord::rekey::seal_control_wrap(community.root_epoch, &control_root, op.secret_key(), &owner_pk)?;
            let grant = MemberGrant { member: community.owner.clone(), role_ids: vec![], control_wrap: Some(wrap) };
            let edition = seal_edition(&build_grant_edition(&cid, &grant, &op_v1)?, &control, op)?;
            self.publish_verified(relays, &edition, "owner control-key grant").await?;
            plan.checkpoints.owner_control_key_published_at = Some(now_ms());
            self.save_plan(import_id, plan).await?;
        }

        // 2. Server icon and banner, rehosted as encrypted blobs before the
        // metadata edition that references them. Best effort: an unreachable
        // CDN or blob host costs the images, never the import.
        if plan.checkpoints.assets_at.is_none() && plan.checkpoints.metadata_published_at.is_none() {
            let rehosted = async {
                if let Some(url) = &plan.guild.icon_url {
                    plan.checkpoints.icon_pointer = Some(rehost_encrypted_image(url, self.io.blobs.as_ref(), op).await?);
                }
                if let Some(url) = &plan.guild.banner_url {
                    plan.checkpoints.banner_pointer = Some(rehost_encrypted_image(url, self.io.blobs.as_ref(), op).await?);
                }
                anyhow::Ok(())
            };
            if let Err(error) = rehosted.await {
                tracing::error!(import = %import_id, error = %format!("{error:#}"), "icon/banner rehost failed");
                plan.checkpoints.assets_error = Some(format!("{error:#}"));
            }
            plan.checkpoints.assets_at = Some(now_ms());
            self.save_plan(import_id, plan).await?;
        }

        if plan.checkpoints.ranked {
            self.publish_ranked(import_id, community, op, plan, relays).await?;
            return self.publish_tail(import_id, community, op, plan, relays).await;
        }

        // 3. The op key's editions, each citing the grant.
        if plan.checkpoints.metadata_published_at.is_none() {
            let mut metadata = json!({ "name": plan.community_name });
            if let Some(d) = &plan.guild.description {
                metadata["description"] = json!(d);
            }
            metadata["relays"] = json!(community.relays);
            if let Some(icon) = &plan.checkpoints.icon_pointer {
                metadata["icon"] = serde_json::to_value(icon)?;
            }
            if let Some(banner) = &plan.checkpoints.banner_pointer {
                metadata["banner"] = serde_json::to_value(banner)?;
            }
            let edition = seal_edition(&build_metadata_edition(&cid, &metadata, &op_v1)?, &control, op)?;
            self.publish_verified(relays, &edition, "community metadata edition").await?;
            plan.checkpoints.metadata_published_at = Some(now_ms());
            self.save_plan(import_id, plan).await?;
        }

        // Channel-access Roles sit below every imported Role. They are peers
        // (CORD-04 §3 lets Roles share a position), and op holds the stock
        // Admin at position 1, so it outranks them and may mint them.
        let access_role_position = plan.roles.len() as u32 + 2;
        let mut position = 0u64;
        for i in 0..plan.channels.len() {
            if !plan.channels[i].selected {
                continue;
            }
            let this_position = position;
            position += 1;
            if plan.channels[i].published_at.is_some() {
                continue;
            }
            let channel_id = plan.channels[i].channel_id_hex.clone().context("selected channel has no id")?;
            // The access Role publishes BEFORE the channel edition, the order
            // Armada's own createChannel takes: a Role scoped to a channel that
            // never appeared is inert, while a private channel whose Role mint
            // then failed is a room with no access list at all.
            if plan.channels[i].is_private() && plan.channels[i].access_role_published_at.is_none() {
                let role = Role::new(
                    &plan.channels[i].access_role_id_hex.clone().context("private channel has no access role")?,
                    &plan.channels[i].name,
                    access_role_position,
                    0,
                    RoleScope::Channel(channel_id.clone()),
                );
                let edition = seal_edition(&build_role_edition(&role, &op_v1)?, &control, op)?;
                self.publish_verified(relays, &edition, &format!("access role edition for #{}", role.name)).await?;
                plan.channels[i].access_role_published_at = Some(now_ms());
                self.save_plan(import_id, plan).await?;
            }
            let channel = &plan.channels[i];
            let mut metadata = json!({ "name": channel.name, "private": channel.is_private() });
            // The arrangement rides Armada's namespaced custom members, not bare
            // `category`/`position` keys, which Armada reads nothing of — an
            // import inventing its own spelling lands as a flat list.
            with_channel_position(&mut metadata, Some(this_position));
            with_channel_category(&mut metadata, channel.category.as_deref());
            // Discord facts Concord has no field for, under our namespace so a
            // client round-trips them: `topic` has no Concord equivalent, and
            // `type` records what the room was on Discord — every Concord
            // channel is callable, so a voice room is a naming convention here.
            if channel.topic.is_some() || channel.kind.is_some() {
                let mut facts = serde_json::Map::new();
                if let Some(topic) = &channel.topic {
                    facts.insert("topic".into(), json!(topic));
                }
                if channel.kind.is_some() {
                    facts.insert("type".into(), json!("voice"));
                }
                if !metadata.get("custom").is_some_and(Value::is_object) {
                    metadata["custom"] = json!({});
                }
                metadata["custom"][DISCORD_IMPORT_METADATA_KEY] = Value::Object(facts);
            }
            let id = hex32(&channel_id).context("channel id is malformed")?;
            let edition = seal_edition(&build_channel_edition(&id, &metadata, &op_v1)?, &control, op)?;
            self.publish_verified(relays, &edition, &format!("channel edition for #{}", channel.name)).await?;
            plan.channels[i].published_at = Some(now_ms());
            self.save_plan(import_id, plan).await?;
        }

        for i in 0..plan.roles.len() {
            if plan.roles[i].published_at.is_some() {
                continue;
            }
            let r = &plan.roles[i];
            let role = Role { color: r.color, ..Role::new(&r.role_id_hex.clone().context("role has no id")?, &r.name, r.position, r.permissions, RoleScope::Server) };
            let edition = seal_edition(&build_role_edition(&role, &op_v1)?, &control, op)?;
            self.publish_verified(relays, &edition, &format!("role edition \"{}\"", role.name)).await?;
            plan.roles[i].published_at = Some(now_ms());
            self.save_plan(import_id, plan).await?;
        }

        self.publish_tail(import_id, community, op, plan, relays).await?;

        // 5. The private-channel keys, handed to the OWNER as a Direct Invite
        // (CORD-05 §6). They cannot ride the public bundle — every joiner reads
        // it, so a key there gates nothing — and the owner never receives one
        // otherwise: they join through that same public link. Only the owner;
        // everyone else's access is a grant of the channel's Role, made from
        // Armada once real npubs exist.
        let private: Vec<&PlannedChannel> = plan.channels.iter().filter(|c| c.selected && c.is_private() && c.key_sealed.is_some()).collect();
        if !private.is_empty() && plan.checkpoints.owner_channel_keys_sent_at.is_none() {
            let mut keys = self.public_bundle(community, plan)?;
            keys.channels = private.iter().map(|c| self.bundle_channel(c)).collect::<anyhow::Result<_>>()?;
            keys.label = Some("Imported from Discord — private channel keys".into());
            let owner_pk = PublicKey::from_hex(&community.owner)?;
            let wrap = concord::direct_invite::send(&keys, op, &owner_pk, None)?;
            // The owner's giftwrap inbox, not the community relays: that is
            // where their client scans (10050 DM relays, else NIP-65 reads).
            let lookup = Filter::new().kinds([Kind::Custom(kinds::DM_RELAYS), Kind::Custom(kinds::RELAY_LIST)]).author(owner_pk).limit(4);
            let inbox = relays.query(vec![lookup]).await.map(|events| inbox_relays_from(&events, &owner_pk)).unwrap_or_default();
            let delivery = (self.io.relays)(invite_delivery_relays(&inbox));
            match delivery.publish(&wrap).await {
                Ok(()) => plan.checkpoints.owner_channel_keys_sent_at = Some(now_ms()),
                // Non-fatal: the community is published and the channels gated.
                // The owner's copy is recoverable by re-running the import —
                // the keys are checkpointed, not re-minted.
                Err(error) => plan.checkpoints.owner_channel_keys_error = Some(format!("{error:#}")),
            }
            self.save_plan(import_id, plan).await?;
        }
        Ok(())
    }

    /// The op key's editions on the ranked Roster (CORD-04 §2), every one
    /// marked and citing the owner-signed Grant: metadata, Roles in Discord's
    /// order, Categories, Channels (a Private one born by a Channel rotation and
    /// sealed, CORD-03 §2), the Discord overwrites and syncs (CORD-04 §8), and a
    /// Writers ledger for each read-only channel (CORD-03 §1).
    async fn publish_ranked(&self, import_id: &str, community: &Membership, op: &Keys, plan: &mut ImportPlan, relays: &dyn RelayLike) -> anyhow::Result<()> {
        let control = community.control_write_stream().context("the portal does not hold this community's control key")?;
        let cid = community.id();
        let binding = edition_binding(&cid);
        let vac = Self::op_vac(community, op, plan)?;
        let op_pk = op.public_key().to_hex();
        let op_v1 = EditionMeta::first(&op_pk, Some(&vac)).marked(&binding);
        let edition = |vsk: &str, eid: &[u8; 32], content: String| seal_edition(&build_edition_rumor(vsk, eid, content, &op_v1), &control, op);

        if plan.checkpoints.metadata_published_at.is_none() {
            let metadata = self.metadata_json(community, plan)?;
            let genesis = plan.checkpoints.owner_metadata_hash_hex.as_deref().and_then(hex32);
            // On top of the owner's genesis edition when there is one, and only
            // when it adds something (an icon, a banner).
            if genesis.is_none() || metadata != Self::genesis_metadata(community, plan) {
                let meta = match &genesis {
                    Some(prev) => EditionMeta { version: 2, prev: Some(prev), ..op_v1 },
                    None => op_v1,
                };
                let e = seal_edition(&build_metadata_edition(&cid, &metadata, &meta)?, &control, op)?;
                self.publish_verified(relays, &e, "community metadata edition").await?;
            }
            plan.checkpoints.metadata_published_at = Some(now_ms());
            self.save_plan(import_id, plan).await?;
        }

        for i in 0..plan.roles.len() {
            if plan.roles[i].published_at.is_some() {
                continue;
            }
            let r = &plan.roles[i];
            let role = Role {
                rank: r.rank.clone(),
                color: r.color,
                display: r.hoist,
                mentionable: r.mentionable,
                ..Role::new(&r.role_id_hex.clone().context("role has no id")?, &r.name, r.position, r.permissions, RoleScope::Server)
            };
            let content = concord::roster::ranked_role_to_json(&role).context("an imported Role needs a rank key")?;
            let e = edition(concord::roster::VSK_RANKED_ROLE, &hex32(&role.role_id).context("role id")?, content)?;
            self.publish_verified(relays, &e, &format!("role edition \"{}\"", role.name)).await?;
            plan.roles[i].published_at = Some(now_ms());
            self.save_plan(import_id, plan).await?;
        }

        for i in 0..plan.categories.len() {
            if plan.categories[i].published_at.is_some() {
                continue;
            }
            let c = &plan.categories[i];
            let id = c.category_id_hex.as_deref().and_then(hex32).context("category has no id")?;
            let e = edition(concord::roster::VSK_CATEGORY, &id, json!({ "name": c.name, "position": c.rank }).to_string())?;
            self.publish_verified(relays, &e, &format!("category edition \"{}\"", c.name)).await?;
            plan.categories[i].published_at = Some(now_ms());
            self.save_plan(import_id, plan).await?;
        }

        let root = community.root_key();
        for i in 0..plan.channels.len() {
            let c = &plan.channels[i];
            if !c.selected || c.published_at.is_some() {
                continue;
            }
            let channel_hex = c.channel_id_hex.clone().context("selected channel has no id")?;
            let id = hex32(&channel_hex).context("channel id is malformed")?;
            let mut meta = serde_json::Map::new();
            meta.insert("name".into(), json!(c.name));
            if let Some(rank) = &c.rank {
                meta.insert("position".into(), json!(rank));
            }
            if let Some(category) = self.category_id_of(plan, c) {
                meta.insert("category".into(), json!(category));
            }
            if let Some(topic) = &c.topic {
                meta.insert("topic".into(), json!(topic));
            }
            match c.kind {
                Some(ChannelKind::Voice) => drop(meta.insert("view".into(), json!("voice"))),
                Some(ChannelKind::Forum) => drop(meta.insert("view".into(), json!("forum"))),
                None => {}
            }
            let content = if c.is_private() {
                let key = self.channel_key(c)?;
                // Born at epoch 1 by a Channel rotation committing to the
                // community root at epoch 0 (CORD-03 §2): the chain it starts is
                // what a later rotation proves continuity from. Armada follows
                // rotations only of channels a member already holds, so the
                // owner's key also goes out as an access delivery, which is how
                // Armada takes a Private Channel it doesn't hold yet (CORD-03 §5).
                if c.rotation_published_at.is_none() {
                    let rumors = concord::rekey::build_channel_rotation(op, &id, 1, 0, &root, &key, std::slice::from_ref(&community.owner), now_ms(), Some(&vac))?;
                    let address: StreamKey = (&concord::derive::channel_rekey_group_key(&root, &id, 1)).into();
                    let plane: StreamKey = (&community.access_plane(&id)).into();
                    relays.register_auth_keys(stream_keys(&[address.clone(), plane.clone()]));
                    for rumor in rumors {
                        let wrap = seal_and_wrap(&rumor, Plane::Rekey, &address, op, WrapOptions::default())?;
                        self.publish_verified(relays, &wrap, &format!("key rotation for #{}", c.name)).await?;
                    }
                    for rumor in concord::delivery::build_access_deliveries(op, &id, 1, &key, std::slice::from_ref(&community.owner), now_ms() / 1000)? {
                        let wrap = seal_and_wrap(&rumor, Plane::Rekey, &plane, op, WrapOptions::default())?;
                        self.publish_verified(relays, &wrap, &format!("the owner's key for #{}", c.name)).await?;
                    }
                    plan.channels[i].rotation_published_at = Some(now_ms());
                    self.save_plan(import_id, plan).await?;
                }
                concord::channel_seal::seal_channel_metadata(&meta, &key, &id, 1, None, Some(&op_pk))?
            } else {
                meta.insert("private".into(), json!(false));
                Value::Object(meta).to_string()
            };
            let name = plan.channels[i].name.clone();
            let e = edition(concord::kinds::VSK_CHANNEL, &id, content)?;
            self.publish_verified(relays, &e, &format!("channel edition for #{name}")).await?;
            plan.channels[i].published_at = Some(now_ms());
            self.save_plan(import_id, plan).await?;
        }

        // Overwrites, Category first so a synced channel resolves at once.
        for i in 0..plan.categories.len() {
            if plan.categories[i].overwrites_published_at.is_some() {
                continue;
            }
            let scope = plan.categories[i].category_id_hex.clone().context("category has no id")?;
            for o in plan.categories[i].overwrites.clone() {
                self.publish_overwrite(relays, &control, op, &op_v1, community, plan, &scope, &o).await?;
            }
            plan.categories[i].overwrites_published_at = Some(now_ms());
            self.save_plan(import_id, plan).await?;
        }
        for i in 0..plan.channels.len() {
            let c = &plan.channels[i];
            if !c.selected {
                continue;
            }
            let scope = c.channel_id_hex.clone().context("selected channel has no id")?;
            // A synced channel reads its Category's overwrites and none of its own
            // (CORD-04 §8), the one that lets a bridge into a Private Channel included.
            // So a Private one that is bridged takes the Category's as its own, as a
            // Discord channel does once a member is added to it.
            let apart = c.synced && c.is_private() && c.bridge && c.bridgeable;
            if c.overwrites_published_at.is_none() {
                let category = plan.categories.iter().find(|k| apart && Some(&k.discord_id) == c.category_discord_id.as_ref());
                for o in category.map_or(&c.overwrites, |k| &k.overwrites).clone() {
                    self.publish_overwrite(relays, &control, op, &op_v1, community, plan, &scope, &o).await?;
                }
                plan.channels[i].overwrites_published_at = Some(now_ms());
                self.save_plan(import_id, plan).await?;
            }
            let c = &plan.channels[i];
            if c.synced && !apart && c.sync_published_at.is_none() {
                if let Some(category) = self.category_id_of(plan, c) {
                    let id = hex32(&scope).context("channel id")?;
                    let e = edition(concord::roster::VSK_SYNC, &concord::derive::sync_locator(&cid, &id), concord::roster::sync_to_json(&scope, Some(&category)))?;
                    self.publish_verified(relays, &e, &format!("sync of #{}", c.name)).await?;
                }
                plan.channels[i].sync_published_at = Some(now_ms());
                self.save_plan(import_id, plan).await?;
            }
        }

        // Read-only channels: without a Writers ledger every reader keeps
        // taking posts at the read address whatever the overwrites say, so the
        // importer, a manager here, mints writer epoch 1 itself (CORD-03 §1).
        for i in 0..plan.channels.len() {
            let c = &plan.channels[i];
            if !c.selected || !c.restricted || c.ledger_published_at.is_some() {
                continue;
            }
            self.mint_writers(relays, &control, op, &op_v1, community, plan, i).await?;
            plan.channels[i].ledger_published_at = Some(now_ms());
            self.save_plan(import_id, plan).await?;
        }
        Ok(())
    }

    /// Writer epoch 1 for a read-only channel: the ledger edition naming its
    /// address and certifier, then the writer secret, certified, to the op key
    /// and the owner, and the certifier to the owner, on the channel's access
    /// plane. The owner's posts stand anywhere already; holding the epoch's
    /// keys is what lets them, as a manager, let writers in from Armada.
    #[allow(clippy::too_many_arguments)]
    async fn mint_writers(&self, relays: &dyn RelayLike, control: &StreamKey, op: &Keys, op_v1: &EditionMeta<'_>, community: &Membership, plan: &ImportPlan, i: usize) -> anyhow::Result<()> {
        use concord::delivery::{WriterDelivery, build_writer_deliveries};
        use concord::writers::{Spell, cert_digest, empty_ledger, ledger_appended, ledger_to_json, sign_writer_cert};
        let c = &plan.channels[i];
        let channel_hex = c.channel_id_hex.clone().context("channel has no id")?;
        let id = hex32(&channel_hex).context("channel id")?;
        let cid = community.id();
        let unsealed = |s: &Option<String>| -> anyhow::Result<[u8; 32]> {
            hex32(&unseal(&self.env.seal_key_hex, &hex::decode(s.as_deref().context("writer secrets were never minted")?)?)?).context("sealed writer secret")
        };
        let (writer_secret, certifier) = (unsealed(&c.writer_sealed)?, Keys::new(SecretKey::from_slice(&unsealed(&c.certifier_sealed)?)?));
        let writer_pk = concord::derive::channel_writer_group_key(&writer_secret, &id, 1).pk_hex();
        let op_pk = op.public_key().to_hex();
        let now = now_ms();
        let spell = Spell::Writer { epoch: 1, pk: writer_pk.clone(), root: community.root_epoch, by: op_pk.clone(), certifier: Some(certifier.public_key().to_hex()) };
        let ledger = ledger_appended(&empty_ledger(&channel_hex), now, spell).context("a first ledger entry always fits")?;
        let meta = EditionMeta { created_at: Some(now / 1000), ..*op_v1 };
        let rumor = build_edition_rumor(concord::roster::VSK_WRITERS, &concord::derive::writers_locator(&cid, &id), ledger_to_json(&ledger), &meta);
        self.publish_verified(relays, &seal_edition(&rumor, control, op)?, &format!("writers ledger for #{}", c.name)).await?;

        let writers = vec![op_pk.clone(), community.owner.clone()];
        let certs = writers
            .iter()
            .filter_map(|w| Some((w.clone(), sign_writer_cert(certifier.secret_key(), &cert_digest(&cid, &id, 1, &hex32(w)?)))))
            .collect();
        let plane: StreamKey = (&community.access_plane(&id)).into();
        relays.register_auth_keys(stream_keys(std::slice::from_ref(&plane)));
        let at = now / 1000;
        let writer_scope = concord::derive::writer_scope(&id);
        let mut rumors = build_writer_deliveries(op, &writer_scope, 1, &writer_secret, &writers, at, &WriterDelivery { writer: Some(writer_pk), certs, mint: true, ..Default::default() })?;
        let certifier_bytes = certifier.secret_key().to_secret_bytes();
        rumors.extend(build_writer_deliveries(
            op,
            &concord::derive::certifier_scope(&id),
            1,
            &certifier_bytes,
            std::slice::from_ref(&community.owner),
            at,
            &WriterDelivery { writer: Some(certifier.public_key().to_hex()), ..Default::default() },
        )?);
        for r in rumors {
            let wrap = seal_and_wrap(&r, Plane::Rekey, &plane, op, WrapOptions::default())?;
            self.publish_verified(relays, &wrap, &format!("writer keys for #{}", c.name)).await?;
        }
        Ok(())
    }

    /// One planned overwrite as a marked vsk-14 edition at its coordinate.
    #[allow(clippy::too_many_arguments)]
    async fn publish_overwrite(
        &self,
        relays: &dyn RelayLike,
        control: &StreamKey,
        op: &Keys,
        op_v1: &EditionMeta<'_>,
        community: &Membership,
        plan: &ImportPlan,
        scope: &str,
        o: &PlannedOverwrite,
    ) -> anyhow::Result<()> {
        use concord::roles::{Overwrite, OverwriteTarget};
        let target = match &o.target {
            PlannedTarget::Everyone => OverwriteTarget::Everyone,
            PlannedTarget::Role { discord_id } => match plan.roles.iter().find(|r| &r.discord_id == discord_id).and_then(|r| r.role_id_hex.clone()) {
                Some(id) => OverwriteTarget::Role(id),
                None => return Ok(()),
            },
        };
        let ow = Overwrite { scope: scope.to_owned(), target, allow: o.allow, deny: o.deny };
        let eid = concord::roster::overwrite_locator(&community.id(), &ow.scope, &ow.target).context("overwrite coordinate")?;
        let e = seal_edition(&build_edition_rumor(concord::roster::VSK_ACL, &eid, concord::roster::overwrite_to_json(&ow), op_v1), control, op)?;
        self.publish_verified(relays, &e, "channel permission edition").await
    }

    /// The Category id a planned channel files under.
    fn category_id_of(&self, plan: &ImportPlan, c: &PlannedChannel) -> Option<String> {
        let discord = c.category_discord_id.as_deref()?;
        plan.categories.iter().find(|k| k.discord_id == discord)?.category_id_hex.clone()
    }

    /// A Private Channel's key, unsealed.
    fn channel_key(&self, c: &PlannedChannel) -> anyhow::Result<[u8; 32]> {
        let sealed = hex::decode(c.key_sealed.as_deref().context("private channel has no key")?)?;
        hex32(&unseal(&self.env.seal_key_hex, &sealed)?).context("sealed channel key is malformed")
    }

    /// The community metadata edition's content.
    /// The metadata the owner signs at genesis: what's known before the op
    /// has rehosted anything.
    fn genesis_metadata(community: &Membership, plan: &ImportPlan) -> Value {
        let mut metadata = json!({ "name": plan.community_name });
        if let Some(d) = &plan.guild.description {
            metadata["description"] = json!(d);
        }
        metadata["relays"] = json!(community.relays);
        metadata
    }

    fn metadata_json(&self, community: &Membership, plan: &ImportPlan) -> anyhow::Result<Value> {
        let mut metadata = Self::genesis_metadata(community, plan);
        if let Some(icon) = &plan.checkpoints.icon_pointer {
            metadata["icon"] = serde_json::to_value(icon)?;
        }
        if let Some(banner) = &plan.checkpoints.banner_pointer {
            metadata["banner"] = serde_json::to_value(banner)?;
        }
        Ok(metadata)
    }

    /// What both Rosters' imports end with: the owner's private emoji packs, the
    /// op key's join and profile, and the public invite bundle, read back before
    /// it is checkpointed because wiring resolves it from the relays.
    async fn publish_tail(&self, import_id: &str, community: &Membership, op: &Keys, plan: &mut ImportPlan, relays: &dyn RelayLike) -> anyhow::Result<()> {
        let guestbook = community.current_guestbook_stream();
        let op_pk = op.public_key().to_hex();
        // The guild's custom emoji are the owner's private packs, which their own
        // client publishes to their own relays (see `ConfirmBody::emoji_packs`).

        if plan.checkpoints.op_join_published_at.is_none() {
            let join = concord::guestbook::join(&op_pk, now_ms(), None);
            relays.publish(&seal_and_wrap(&join, Plane::Guestbook, &guestbook, op, WrapOptions::default())?).await?;
            plan.checkpoints.op_join_published_at = Some(now_ms());
            self.save_plan(import_id, plan).await?;
        }

        if plan.checkpoints.profile_published_at.is_none() {
            let profile = json!({
                "name": format!("{} importer", plan.community_name),
                "about": "Operational account of the Armada bridge portal: imported this community from Discord and runs its bridges. Holds an Admin role the owner can revoke.",
                "bot": true,
            });
            relays.publish(&EventBuilder::new(Kind::Metadata, profile.to_string()).finalize(op)?).await?;
            plan.checkpoints.profile_published_at = Some(now_ms());
            self.save_plan(import_id, plan).await?;
        }

        // 4. The public invite bundle at the owner's registered link. Wiring
        // resolves this bundle back FROM the relays, so only checkpoint once a
        // read-back proves it landed.
        let row = self.row(import_id, None).await?.context("import row vanished")?;
        let (Some(invite_sealed), Some(link_sealed)) = (&row.invite_url_sealed, &row.link_signer_sk_sealed) else {
            bail!("import lost its sealed invite material");
        };
        let link_keys = Keys::new(SecretKey::from_hex(&unseal(&self.env.seal_key_hex, link_sealed)?)?);
        let parsed = parse_invite_link(&unseal(&self.env.seal_key_hex, invite_sealed)?).context("stored invite URL no longer parses")?;
        let bundle = self.public_bundle(community, plan)?;
        let bundle_filter = Filter::new().kind(Kind::Custom(kinds::INVITE_BUNDLE)).author(link_keys.public_key()).limit(1);
        let mut visible = relays.query(vec![bundle_filter.clone()]).await.is_ok_and(|e| !e.is_empty());
        for _ in 0..4 {
            if visible {
                break;
            }
            let _ = relays.publish(&build_bundle_event(&bundle, &parsed.token, &link_keys)?).await;
            tokio::time::sleep(self.io.publish_retry).await;
            visible = relays.query(vec![bundle_filter.clone()]).await.is_ok_and(|e| !e.is_empty());
        }
        if !visible {
            bail!("invite bundle did not become readable on the community relays; retry the import");
        }
        if plan.checkpoints.invite_published_at.is_none() {
            plan.checkpoints.invite_published_at = Some(now_ms());
            self.save_plan(import_id, plan).await?;
        }

        Ok(())
    }

    /// The finished import that minted `community_id` for this Discord user:
    /// the communities whose operator key the portal holds, and so the only
    /// ones it can add channels to.
    pub async fn import_for_community(&self, community_id: &str, owner_discord_id: &str) -> anyhow::Result<Option<String>> {
        let row = self
            .pool
            .get()
            .await?
            .query_opt(
                "SELECT import_id::text FROM imports WHERE owner_discord_id = $1 AND community_id = $2 AND status = 'done'
                 ORDER BY updated_at DESC LIMIT 1",
                &[&owner_discord_id, &community_id],
            )
            .await?;
        Ok(row.map(|r| r.get(0)))
    }

    /// Whether `root` is the genesis root this portal minted for `community_id`.
    ///
    /// This is the anchor for the communities CORD-05 §1's check can't vouch
    /// for: before the owner signed genesis metadata (9164043), the op key did,
    /// so those planes hold no owner-signed metadata edition and read as
    /// Forged. No forger can produce a root that only this portal ever held.
    pub async fn minted_root(&self, community_id: &str, root: &str) -> anyhow::Result<bool> {
        let rows = self
            .pool
            .get()
            .await?
            .query("SELECT community_sealed FROM imports WHERE community_id = $1 AND community_sealed IS NOT NULL", &[&community_id])
            .await?;
        for row in rows {
            let secrets: CommunitySecrets = serde_json::from_str(&unseal(&self.env.seal_key_hex, &row.get::<_, Vec<u8>>(0))?)?;
            if secrets.community_root.eq_ignore_ascii_case(root) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Publish new public channels into a community this portal imported, as
    /// the operator key the owner granted Admin, and return their ids in order.
    ///
    /// The grant is revocable from Armada, and a revoked one makes these
    /// editions inert rather than refused: they land on the relays and every
    /// fold ignores them. So the result is checked against a fold before it is
    /// returned — a channel that no member would see must not be bridged.
    pub async fn create_channels(&self, import_id: &str, channels: &[(String, Option<String>)]) -> anyhow::Result<Vec<String>> {
        let (genesis, op, plan) = self.load(import_id).await?;
        let relays = (self.io.relays)(genesis.relays.clone());
        relays.register_auth_keys(stream_keys(&genesis.control_streams()));
        // Judged by the community as it stands, not as the import left it: the
        // owner may have switched a legacy import to ranked roles since, and an
        // unmarked Channel edition there describes only a Channel the switch
        // listed (CORD-04 §2), so it would be silently ignored.
        let reader = bridge::client::ConcordClient::new(genesis, relays.clone(), op.clone());
        let mut now = reader.sync_control().await?;
        // And at the root it stands on. The sealed secrets are genesis's, epoch
        // 0; after a Refounding a Channel edition there lands on a plane
        // nobody reads. The op is staff, so the rotation carries it the new
        // root and staff key, which it opens with its own key.
        let base = reader.adopt_base_rotations().await;
        if base.excluded.is_some() {
            bail!("a Refounding removed the portal's operator key from this community; it can no longer add channels");
        }
        if base.adopted.is_some() {
            now = reader.sync_control().await?;
        }
        let community: Membership = (*reader.community()).clone();
        let control = community.control_write_stream().context("the portal does not hold this community's control key")?;
        relays.register_auth_keys(stream_keys(&community.control_streams()));
        let vac = Self::op_vac(&community, &op, &plan)?;
        let op_pk = op.public_key().to_hex();
        let binding = edition_binding(&community.id());
        let ranked = now.ranked;
        let op_v1 = if ranked { EditionMeta::first(&op_pk, Some(&vac)).marked(&binding) } else { EditionMeta::first(&op_pk, Some(&vac)) };
        let first_position = plan.channels.iter().filter(|c| c.selected).count() as u64;
        let mut ids = Vec::new();
        let mut placed: Vec<(Option<String>, String)> = Vec::new();
        for (i, (name, category)) in channels.iter().enumerate() {
            let id = random32();
            let mut metadata = json!({ "name": name, "private": false });
            let mut sync_to = None;
            if ranked {
                // Filed under the live Category of that name, if any, and
                // ordered last within it: position keys restart per Category.
                let wanted = category.as_deref().map(str::trim).filter(|c| !c.is_empty());
                let cat = wanted.and_then(|w| now.categories.values().filter(|k| !k.deleted).find(|k| k.name == w)).map(|k| k.id_hex.clone());
                let last = now
                    .channels
                    .values()
                    .filter(|c| !c.deleted && c.category_id == cat)
                    .filter_map(|c| c.rank.clone())
                    .chain(placed.iter().filter(|(c, _)| *c == cat).map(|(_, r)| r.clone()))
                    .filter(|r| concord::rank::is_rank_key(r))
                    .max();
                let rank = concord::rank::rank_between(last.as_deref(), None).context("no rank key left after the last channel")?;
                metadata["position"] = json!(rank);
                placed.push((cat.clone(), rank));
                if let Some(cat) = &cat {
                    metadata["category"] = json!(cat);
                }
                sync_to = cat;
            } else {
                with_channel_position(&mut metadata, Some(first_position + i as u64));
                with_channel_category(&mut metadata, category.as_deref());
            }
            let edition = seal_edition(&build_channel_edition(&id, &metadata, &op_v1)?, &control, &op)?;
            self.publish_verified(relays.as_ref(), &edition, &format!("channel edition for #{name}")).await?;
            // A public Channel made inside a Category takes its rules, as
            // Armada files one (CORD-04 §8); unsynced, a Category that closes
            // its channels to @everyone would leave this one open to all.
            if let Some(cat) = sync_to {
                let channel_hex = to_hex(&id);
                let rumor = build_edition_rumor(
                    concord::roster::VSK_SYNC,
                    &concord::derive::sync_locator(&community.id(), &id),
                    concord::roster::sync_to_json(&channel_hex, Some(&cat)),
                    &op_v1,
                );
                self.publish_verified(relays.as_ref(), &seal_edition(&rumor, &control, &op)?, &format!("sync of #{name}")).await?;
            }
            ids.push(to_hex(&id));
        }
        let reader = bridge::client::ConcordClient::new(community, relays, Keys::generate());
        for attempt in 0..5 {
            reader.sync_control().await?;
            if ids.iter().all(|id| reader.channel(id).is_some()) {
                return Ok(ids);
            }
            if attempt < 4 {
                tokio::time::sleep(self.io.publish_retry).await;
            }
        }
        bail!("the new channels did not appear in the community; the bridge's Admin role may have been revoked in Armada")
    }

    fn public_bundle(&self, community: &Membership, plan: &ImportPlan) -> anyhow::Result<InviteBundle> {
        Ok(serde_json::from_value(json!({
            "community_id": community.community_id,
            "owner": community.owner,
            "owner_salt": community.owner_salt,
            "community_root": community.root,
            "root_epoch": 0,
            // Read access to the Control Plane, never write (CORD-02 §7).
            "control_pk": community.control_pk,
            "channels": [],
            "relays": community.relays,
            "name": plan.community_name,
            "creator_npub": community.owner,
            "label": "Imported from Discord",
        }))?)
    }

    fn bundle_channel(&self, c: &PlannedChannel) -> anyhow::Result<concord::invite::BundleChannel> {
        let sealed = hex::decode(c.key_sealed.as_deref().context("private channel has no key")?)?;
        Ok(concord::invite::BundleChannel {
            id: c.channel_id_hex.clone().context("channel has no id")?,
            key: unseal(&self.env.seal_key_hex, &sealed)?,
            epoch: 0,
            name: c.name.clone(),
        })
    }
}

impl Importer {
    /// Backfill the newest HISTORY_MESSAGE_CAP messages of every bridged channel
    /// that opted in, oldest to newest so replies resolve, through the SAME
    /// router the live bridge uses (puppets, transforms, rehosting, mapping).
    async fn import_history(&self, import_id: &str, plan: &mut ImportPlan) -> anyhow::Result<()> {
        let pending: Vec<usize> = (0..plan.channels.len())
            .filter(|&i| {
                let c = &plan.channels[i];
                c.selected && c.bridge && c.bridgeable && c.history && c.history_done_at.is_none()
            })
            .collect();
        if pending.is_empty() {
            return Ok(());
        }
        self.set_status(import_id, "history", None).await?;
        for i in pending {
            self.backfill_channel(import_id, plan, i).await?;
        }
        Ok(())
    }

    /// Re-run history for a finished import (recovery for the silent-skip
    /// bug): clears the done markers so opted-in channels backfill again,
    /// deduped against the messages table. Nothing is re-minted.
    pub async fn rerun_history(self: &Arc<Self>, import_id: &str, owner_discord_id: &str) -> anyhow::Result<()> {
        let row = self.row(import_id, Some(owner_discord_id)).await?.context("no such import")?;
        if row.status != "done" && row.status != "failed" {
            bail!("import is {}; only a finished import can re-run history", row.status);
        }
        let mut plan = row.plan;
        let mut any = false;
        for c in plan.channels.iter_mut().filter(|c| c.selected && c.bridge && c.bridgeable && c.history) {
            c.history_done_at = None;
            // Start over from the top: the cursor may have been advanced past
            // messages that never published. The per-community dedupe absorbs
            // the overlap.
            c.history_cursor = None;
            c.history_imported = Some(0);
            any = true;
        }
        if !any {
            bail!("no channels opted into history");
        }
        // Flip the status here, synchronously, so a client polling right after
        // this request never sees the stale 'done'.
        self.pool
            .get()
            .await?
            .execute(
                "UPDATE imports SET plan = $2, history_progress = '{}', status = 'history', status_detail = NULL, updated_at = now()
                 WHERE import_id = ($1::text)::uuid",
                &[&import_id, &plan_json(&plan)],
            )
            .await?;
        self.spawn_pipeline(import_id, true);
        Ok(())
    }

    async fn run_history_only(&self, import_id: &str) -> anyhow::Result<()> {
        let mut plan = self.row(import_id, None).await?.context("import row vanished")?.plan;
        self.import_history(import_id, &mut plan).await?;
        self.set_status(import_id, "done", None).await
    }

    async fn backfill_channel(&self, import_id: &str, plan: &mut ImportPlan, i: usize) -> anyhow::Result<()> {
        let discord_id = plan.channels[i].discord_id.clone();
        let name = plan.channels[i].name.clone();
        // Re-fold control so the running bridge knows the channels the import
        // just created; without this the router silently skips every history
        // message (the invisible-history bug).
        let _ = self.host.resync_for(&discord_id).await;
        let Some((router, link)) = self.host.router_for(&discord_id) else {
            tracing::warn!(import = %import_id, channel = %name, "no live bridge; history skipped");
            plan.channels[i].history_done_at = Some(now_ms());
            return self.save_plan(import_id, plan).await;
        };

        // Collect the newest cap-worth, stopping at the resume cursor
        // (everything at or below it already published on a prior run).
        let cursor = plan.channels[i].history_cursor.as_deref().and_then(|c| c.parse::<u64>().ok());
        let history = self.io.history.clone();
        let channel = discord_id.clone();
        let page_before = move |before: Option<String>| history(channel.clone(), before);
        let collected = newest_messages(&page_before, cursor, HISTORY_MESSAGE_CAP as usize).await?;

        let mut published = plan.channels[i].history_imported.unwrap_or(0);
        let mut skipped = 0;
        for message in collected {
            if message.kind != 0 && message.kind != 19 {
                continue;
            }
            match copy_discord_message(&self.pool, &router, &link, &message, self.io.publish_retry).await {
                Ok(Copied::Skipped) => {
                    // A skip, not a success: do NOT count it or advance the
                    // cursor past it, or a resume never retries it — that was
                    // the silent-history-loss bug.
                    skipped += 1;
                    continue;
                }
                Ok(Copied::Present) => {}
                Ok(Copied::Published) => {
                    self.history_published.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    tokio::time::sleep(Duration::from_millis(25)).await; // relay pacing
                }
                Err(error) => {
                    // The cursor stays at the last message that landed.
                    self.save_plan(import_id, plan).await?;
                    return Err(error.context(format!("relays kept refusing #{name}'s history; re-run history to resume")));
                }
            }
            published += 1;
            plan.channels[i].history_imported = Some(published);
            plan.channels[i].history_cursor = Some(message.id.clone());
            if published.is_multiple_of(20) {
                self.save_progress(import_id, &discord_id, published, &message.id).await?;
            }
        }
        if skipped > 0 {
            tracing::warn!(
                import = %import_id, channel = %name, skipped,
                "history messages skipped (bot/webhook-authored, empty after conversion, or channel not in bridge fold)",
            );
        }
        plan.channels[i].history_done_at = Some(now_ms());
        self.save_plan(import_id, plan).await
    }

    /// Let a bridge into a private channel the owner ticked for mirroring.
    ///
    /// 1. Grant the bridge's npub the channel-scoped access Role: the access
    ///    list Armada shows and revokes from. Without it the bridge would hold
    ///    a key nobody can see it holding, and a revoke would remove nothing.
    /// 2. Hand it the key as a Direct Invite (CORD-05 §6), published where the
    ///    bridge scans at boot. Nothing is persisted for it: the wrap is a
    ///    durable relay event, so a restart re-reads the same key.
    ///
    /// Rotation is still not covered: a rekey after a revoke mints an epoch the
    /// bridge does not follow, so it goes quiet on that channel until
    /// re-granted. That is the known bound on this feature.
    ///
    /// On the ranked Roster the access list is the Channel's overwrites and
    /// the key travels on its access plane (CORD-03 §5, CORD-04 §8): a member
    /// overwrite lets the bridge's npub view and post, and an access delivery
    /// hands it the key, which it takes at every start. Rotations it follows
    /// at its next start too.
    async fn admit_bridge_to_private_channel(&self, relays: &dyn RelayLike, community: &Membership, op: &Keys, plan: &ImportPlan, i: usize, bridge_pk: &str) -> anyhow::Result<()> {
        let channel = &plan.channels[i];
        let control = community.control_write_stream().context("the portal does not hold this community's control key")?;
        let vac = Self::op_vac(community, op, plan)?;
        let op_pk = op.public_key().to_hex();
        if plan.checkpoints.ranked {
            use concord::roles::perm;
            let binding = edition_binding(&community.id());
            let op_v1 = EditionMeta::first(&op_pk, Some(&vac)).marked(&binding);
            let scope = channel.channel_id_hex.clone().context("channel has no id")?;
            let lets_in = perm::VIEW_CHANNEL | perm::SEND_MESSAGES | perm::SEND_IN_THREADS | perm::READ_MESSAGE_HISTORY | perm::ATTACH_FILES | perm::ADD_REACTIONS;
            let ow = concord::roles::Overwrite { scope: scope.clone(), target: concord::roles::OverwriteTarget::Member(bridge_pk.to_owned()), allow: lets_in, deny: 0 };
            let eid = concord::roster::overwrite_locator(&community.id(), &ow.scope, &ow.target).context("overwrite coordinate")?;
            let e = seal_edition(&build_edition_rumor(concord::roster::VSK_ACL, &eid, concord::roster::overwrite_to_json(&ow), &op_v1), &control, op)?;
            self.publish_verified(relays, &e, &format!("bridge access to #{}", channel.name)).await?;
            let id = hex32(&scope).context("channel id")?;
            let plane: StreamKey = (&community.access_plane(&id)).into();
            relays.register_auth_keys(stream_keys(std::slice::from_ref(&plane)));
            for r in concord::delivery::build_access_deliveries(op, &id, 1, &self.channel_key(channel)?, &[bridge_pk.to_owned()], now_ms() / 1000)? {
                let wrap = seal_and_wrap(&r, Plane::Rekey, &plane, op, WrapOptions::default())?;
                self.publish_verified(relays, &wrap, &format!("bridge key for #{}", channel.name)).await?;
            }
            return Ok(());
        }
        let grant = MemberGrant { member: bridge_pk.to_owned(), role_ids: vec![channel.access_role_id_hex.clone().context("no access role")?], control_wrap: None };
        let edition = seal_edition(&build_grant_edition(&community.id(), &grant, &EditionMeta::first(&op_pk, Some(&vac)))?, &control, op)?;
        relays.publish(&edition).await?;

        let mut bundle = self.public_bundle(community, plan)?;
        bundle.channels = vec![self.bundle_channel(channel)?];
        bundle.label = Some(format!("Bridge access — {}", channel.name));
        relays.publish(&concord::direct_invite::send(&bundle, op, &PublicKey::from_hex(bridge_pk)?, None)?).await
    }

    /// The bridge to wire a planned channel with: the one an earlier run couldn't
    /// start, or a new one. `None` where another already mirrors its Discord channel:
    /// one live bridge each is a database invariant (migration 017), so activating a
    /// second would throw and take the import down.
    async fn bridge_for(&self, import: &ImportRow, invite_url: &str, community: &Membership, plan: &ImportPlan, c: &PlannedChannel) -> anyhow::Result<Option<BridgeRow>> {
        let db = self.pool.get().await?;
        let sql = format!("SELECT {BRIDGE_COLUMNS} FROM bridges WHERE discord_channel_id = $1 AND status IN ('pending_confirm', 'active')");
        if let Some(live) = db.query_opt(&sql, &[&c.discord_id]).await? {
            let live = BridgeRow::from_row(&live);
            let ours = live.status == "active" && live.community_id.as_ref() == Some(&community.community_id) && live.concord_channel_id == c.channel_id_hex;
            return Ok(ours.then_some(live));
        }
        let sql = format!(
            "INSERT INTO bridges (owner_discord_id, status, invite_url_sealed, community_id, community_name,
               discord_guild_id, discord_channel_id, concord_channel_id)
             VALUES ($1, 'draft', $2, $3, $4, $5, $6, $7) RETURNING {BRIDGE_COLUMNS}"
        );
        let inserted = db
            .query_one(
                &sql,
                &[
                    &import.owner_discord_id,
                    &seal(&self.env.seal_key_hex, invite_url)?,
                    &community.community_id,
                    &plan.community_name,
                    &import.discord_guild_id,
                    &c.discord_id,
                    &c.channel_id_hex,
                ],
            )
            .await?;
        drop(db);
        // Mint the identity first, so a private channel's key can reach it
        // before it boots — key intake happens once, at start.
        self.host.provision_imported(&BridgeRow::from_row(&inserted), c.is_private() && !plan.checkpoints.ranked).await.map(Some)
    }

    /// Create and activate a bridges row per selected text channel, with no
    /// consent gate: the portal custodially owns the community it just minted.
    async fn wire_bridges(&self, import_id: &str, community: &Membership, op: &Keys, plan: &mut ImportPlan) -> anyhow::Result<()> {
        self.set_status(import_id, "wiring", None).await?;
        let row = self.row(import_id, None).await?.context("import row vanished")?;
        let invite_url = unseal(&self.env.seal_key_hex, row.invite_url_sealed.as_deref().context("import lost its invite URL before wiring")?)?;
        // One set of connections for every channel: a relay that is down costs its
        // connect timeout once, not once each.
        let relays = (self.io.relays)(community.relays.clone());
        relays.register_auth_keys(stream_keys(&community.control_streams()));
        for i in 0..plan.channels.len() {
            let c = &plan.channels[i];
            if !c.selected || !c.bridge || !c.bridgeable || c.bridge_id.is_some() {
                continue;
            }
            let discord_id = c.discord_id.clone();
            let Some(bridge) = self.bridge_for(&row, &invite_url, community, plan, c).await? else {
                // Someone already bridged it by hand. Note it and move on; the
                // owner can unlink the old bridge and re-run.
                plan.channels[i].bridge_skipped = Some("another bridge already mirrors this Discord channel".into());
                self.save_plan(import_id, plan).await?;
                continue;
            };
            if c.is_private() && c.key_sealed.is_some() {
                let pk = bridge.primary_pk.as_deref().context("provisioned bridge has no primary key")?;
                self.admit_bridge_to_private_channel(relays.as_ref(), community, op, plan, i, pk).await?;
            }
            // Resolving the invite inside start races relay propagation of the
            // fresh bundle; a couple of spaced retries absorb that.
            let mut last_error = None;
            for attempt in 0..3 {
                if attempt > 0 {
                    tokio::time::sleep(self.io.publish_retry * 2).await;
                }
                match self.host.start_imported(&bridge).await {
                    Ok(()) => {
                        last_error = None;
                        break;
                    }
                    Err(error) => last_error = Some(error),
                }
            }
            if let Some(error) = last_error {
                self.host.start_later(&bridge.bridge_id);
                // This channel's own trouble, which stops no other's bridge. Anything
                // else would, so the import stops there, for its owner to retry.
                if !error.is::<ChannelNotFound>() {
                    return Err(error);
                }
                tracing::warn!(import = %import_id, bridge = %bridge.bridge_id, channel = %c.name, "a bridge can't read its channel; going on without it");
                plan.channels[i].bridge_skipped = Some("its bridge can't read this channel yet; the portal keeps trying".into());
                self.save_plan(import_id, plan).await?;
                continue;
            }
            plan.channels[i].bridge_id = Some(bridge.bridge_id);
            plan.channels[i].bridge_skipped = None;
            // Wait until the running bridge's fold contains this channel, so the
            // backfill that follows doesn't skip every message.
            let channel_id = plan.channels[i].channel_id_hex.clone().unwrap_or_default();
            for attempt in 0..5 {
                let _ = self.host.resync_for(&discord_id).await;
                if self.host.channel_known(&discord_id, &channel_id) {
                    break;
                }
                if attempt < 4 {
                    tokio::time::sleep(self.io.publish_retry).await;
                }
            }
            self.save_plan(import_id, plan).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use bridge::client::ConcordClient;
    use bridge::relays::MemoryRelay;
    use concord::roles::perm;
    use concord::stream::StreamKey;

    const SEAL_KEY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    async fn test_pool() -> Option<Pool> {
        let url = std::env::var("DATABASE_URL").unwrap_or_else(|_| "postgres://postgres:test@127.0.0.1:55432/bridge".into());
        let pool = bridge::db::connect(&url, 4).ok()?;
        if tokio::time::timeout(Duration::from_secs(3), pool.get()).await.ok()?.is_err() {
            eprintln!("skipping: no database at DATABASE_URL");
            return None;
        }
        bridge::db::migrate(&pool).await.unwrap();
        Some(pool)
    }

    /// Provisions bridges the way the manager does, all with one bot, and starts one only as
    /// far as reading its channel with the keys that bot was handed.
    struct FakeHost {
        pool: Pool,
        relay: MemoryRelay,
        bot: Keys,
        /// Discord channels whose bridge fails to start, and why.
        failing: Mutex<HashMap<String, fn() -> anyhow::Error>>,
        /// The bridges left to the portal to start.
        left: Mutex<Vec<String>>,
    }

    impl FakeHost {
        fn new(pool: &Pool, relay: &MemoryRelay) -> Arc<FakeHost> {
            Arc::new(FakeHost { pool: pool.clone(), relay: relay.clone(), bot: Keys::generate(), failing: Mutex::default(), left: Mutex::default() })
        }
    }

    #[async_trait]
    impl BridgeHost for FakeHost {
        async fn provision_imported(&self, row: &BridgeRow, _own_bot: bool) -> anyhow::Result<BridgeRow> {
            self.pool
                .get()
                .await?
                .execute("UPDATE bridges SET status = 'active', primary_pk = $2 WHERE bridge_id = ($1::text)::uuid", &[&row.bridge_id, &self.bot.public_key().to_hex()])
                .await?;
            Ok(crate::manager::bridge_by_id(&self.pool, &row.bridge_id).await?.unwrap())
        }
        async fn start_imported(&self, row: &BridgeRow) -> anyhow::Result<()> {
            if let Some(why) = lock(&self.failing).get(row.discord_channel_id.as_deref().unwrap()) {
                return Err(why());
            }
            let invite = unseal(SEAL_KEY, row.invite_url_sealed.as_deref().unwrap())?;
            let joined = bridge::client::resolve_invite(&invite, &self.relay).await?.membership;
            let client = ConcordClient::new(joined.clone(), Arc::new(self.relay.clone()), self.bot.clone());
            let folded = client.sync_control().await?;
            client.set_community(bridge::key_intake::intake_access_keys(&self.relay, &self.bot, &joined, &folded).await.community);
            client.channel(row.concord_channel_id.as_deref().unwrap()).map(drop).ok_or_else(|| ChannelNotFound.into())
        }
        fn start_later(&self, bridge_id: &str) {
            lock(&self.left).push(bridge_id.to_owned());
        }
        async fn resync_for(&self, _: &str) -> anyhow::Result<()> {
            Ok(())
        }
        fn channel_known(&self, _: &str, _: &str) -> bool {
            true
        }
        fn router_for(&self, _: &str) -> Option<(Arc<BridgeRouter>, ChannelLink)> {
            None
        }
    }

    struct NoBlobs;

    #[async_trait]
    impl BlobPort for NoBlobs {
        async fn download(&self, url: &str, _: usize) -> anyhow::Result<(Vec<u8>, String)> {
            bail!("unreachable CDN {url}")
        }
        async fn upload(&self, _: &[u8], _: &str, _: &Keys) -> anyhow::Result<bridge::blossom::Uploaded> {
            bail!("no blob host")
        }
    }

    /// Discord ids are prefixed with `p` (unique per run) so a failed run's
    /// leftover bridges never trip the one-bridge-per-channel guard.
    fn snapshot(guild_id: &str, p: &str) -> crate::discord_rest::GuildSnapshot {
        serde_json::from_value(json!({
            "guild": {
                "id": guild_id, "name": "Lynch Park", "icon": "abc", "approximate_member_count": 12,
                "roles": [
                    // Discord's default: create invite, view, send, react, read history.
                    { "id": guild_id, "name": "@everyone", "permissions": "68673", "color": 0, "hoist": false, "position": 0, "managed": false },
                    { "id": "11", "name": "Mods", "permissions": "8192", "color": 255, "hoist": true, "position": 2, "managed": false, "mentionable": true },
                ],
                "emojis": [{ "id": "77", "name": "blob" }],
            },
            "channels": [
                // The category denies @everyone reactions; #general follows it, so it imports synced.
                { "id": format!("{p}20"), "name": "Talk", "type": 4, "position": 0,
                  "permission_overwrites": [{ "id": guild_id, "type": 0, "allow": "0", "deny": "64" }] },
                { "id": format!("{p}21"), "name": "general", "type": 0, "position": 0, "parent_id": format!("{p}20"), "topic": "hi",
                  "permission_overwrites": [{ "id": guild_id, "type": 0, "allow": "0", "deny": "64" }] },
                { "id": format!("{p}22"), "name": "mods", "type": 0, "position": 1, "parent_id": format!("{p}20"),
                  "permission_overwrites": [{ "id": guild_id, "type": 0, "allow": "0", "deny": "1024" }, { "id": "11", "type": 0, "allow": "1024", "deny": "0" }] },
                { "id": format!("{p}23"), "name": "Lounge", "type": 2, "position": 2 },
                // Only staff post announcements.
                { "id": format!("{p}24"), "name": "news", "type": 5, "position": 3,
                  "permission_overwrites": [{ "id": guild_id, "type": 0, "allow": "0", "deny": "2048" }] },
            ],
        }))
        .unwrap()
    }

    fn sign(template: &EventTemplate, keys: &Keys) -> SignedSeal {
        let tags = template.tags.iter().map(|t| Tag::parse(t.clone()).unwrap()).collect::<Vec<_>>();
        let event = EventBuilder::new(Kind::Custom(template.kind), template.content.clone())
            .tags(tags)
            .custom_created_at(Timestamp::from(template.created_at))
            .finalize(keys)
            .unwrap();
        serde_json::from_str(&event.as_json()).unwrap()
    }

    #[tokio::test]
    async fn imports_a_guild_that_armada_reads_back_as_planned() {
        let Some(pool) = test_pool().await else { return };
        let guild_id = format!("9{}", std::process::id());
        let owner_discord = format!("test-importer-{}", std::process::id());
        let relay = MemoryRelay::new();
        let env = crate::env::PortalEnv::from_env(|k| match k {
            "PORTAL_SEAL_KEY" => Some(SEAL_KEY.into()),
            "DATABASE_URL" => Some("postgres://unused".into()),
            "INVITE_BASE_URL" => Some("https://armada.example".into()),
            _ => None,
        })
        .unwrap();
        let wire = relay.clone();
        let io = ImporterIo {
            relays: Arc::new(move |_| Arc::new(wire.clone()) as Arc<dyn RelayLike>),
            history: Arc::new(|_, _| Box::pin(async { Ok(Some(vec![])) })),
            vet_relays: Arc::new(|_| Box::pin(async { Ok(()) })),
            publish_retry: Duration::from_millis(5),
            blobs: Arc::new(NoBlobs),
        };
        let importer = Importer::new(pool.clone(), env, FakeHost::new(&pool, &relay), io);

        let p = guild_id.clone();
        let plan = build_import_plan(&snapshot(&guild_id, &p));
        let import_id: String = pool
            .get()
            .await
            .unwrap()
            .query_one(
                "INSERT INTO imports (owner_discord_id, discord_guild_id, plan) VALUES ($1, $2, $3) RETURNING import_id::text",
                &[&owner_discord, &guild_id, &plan_json(&plan)],
            )
            .await
            .unwrap()
            .get(0);

        let owner = Keys::generate();
        let salt = concord::random32();
        let body = PrepareBody {
            owner_npub: Some(owner.public_key().to_bech32().unwrap()),
            relays: Some(vec!["wss://relay.test".into()]),
            channels: Some(vec![ChannelToggle { discord_id: format!("{p}22"), bridge: Some(true), ..Default::default() }]),
            owner_salt: Some(hex::encode(salt)),
        };
        let prepared = importer.prepare(&import_id, &owner_discord, body.clone()).await.unwrap();
        assert_eq!(prepared.owner, owner.public_key().to_hex());
        // The id commits to the owner's own salt, so the client knows the Community is new.
        let cid = concord::derive::community_id_of(&hex32(&prepared.owner).unwrap(), &salt);
        // And the root opens the Join it signs: a Join, the owner's, and nothing else.
        let gb = concord::derive::guestbook_group_key(&hex32(&prepared.community_root).unwrap(), &cid, 0);
        let join_template = &prepared.templates.iter().find(|t| t.purpose == OwnerSignPurpose::OwnerJoin).unwrap().template;
        let join: serde_json::Value = serde_json::from_str(&concord::nip44::decrypt_str(&gb.conv_key, &join_template.content).unwrap()).unwrap();
        assert_eq!((join["kind"].as_u64(), join["content"].as_str(), join["pubkey"].as_str()), (Some(kinds::JOIN_LEAVE as u64), Some("join"), Some(prepared.owner.as_str())));
        // A salt already spent on a Community names one that exists.
        let second: String = pool
            .get()
            .await
            .unwrap()
            .query_one(
                "INSERT INTO imports (owner_discord_id, discord_guild_id, plan) VALUES ($1, $2, $3) RETURNING import_id::text",
                &[&owner_discord, &format!("{guild_id}9"), &plan_json(&plan)],
            )
            .await
            .unwrap()
            .get(0);
        let err = importer.prepare(&second, &owner_discord, body).await.unwrap_err();
        assert!(format!("{err:#}").contains("already exists"), "{err:#}");
        let templates = prepared.templates;

        // A signature from anyone but the owner is refused.
        let forged = ConfirmBody { signed_events: Some(templates.iter().map(|t| sign(&t.template, &Keys::generate())).collect()), ..Default::default() };
        assert!(importer.confirm(&import_id, &owner_discord, forged).await.is_err());

        // The guild's emoji, as the owner's browser saves them: its signer
        // encrypts each pack's tags to the owner (NIP-44) and signs the set.
        assert_eq!(prepared.emoji_packs.len(), 1);
        let pack = &prepared.emoji_packs[0];
        assert_eq!(pack.template.tags.len(), 1, "only the d is in the open");
        assert!(pack.template.tags[0][1].starts_with("pack-"), "a random d, as armada's private packs have");
        let to_self = concord::derive::conversation_key(owner.secret_key(), &owner.public_key());
        let encrypted = EventTemplate { content: concord::nip44::encrypt_str(&to_self, &serde_json::to_string(&pack.private_tags).unwrap()).unwrap(), ..pack.template.clone() };
        let signed_events = Some(templates.iter().map(|t| sign(&t.template, &owner)).collect::<Vec<_>>());
        // A client from before packs were its own to publish still sends one: it is ignored.
        let signed = ConfirmBody { signed_events, emoji_packs: Some(vec![sign(&encrypted, &owner)]) };
        importer.confirm(&import_id, &owner_discord, signed).await.unwrap();
        let mut status = String::new();
        for _ in 0..200 {
            let (row, _) = importer.get(&import_id, &owner_discord).await.unwrap().unwrap();
            status = row.status.clone();
            if status == "done" || status == "failed" {
                assert_eq!(status, "done", "{:?}", row.status_detail);
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(status, "done");
        let (row, invite) = importer.get(&import_id, &owner_discord).await.unwrap().unwrap();
        let cp = &row.plan.checkpoints;
        assert!(cp.assets_error.is_some(), "an unreachable CDN costs the icon, not the import");
        assert!(cp.ranked);

        // A member joining through the minted invite sees what the plan promised,
        // on the ranked Roster (CORD-04 §2).
        let joined = bridge::client::resolve_invite(&invite.unwrap(), &relay).await.unwrap();
        let member = ConcordClient::new(joined.membership.clone(), Arc::new(relay.clone()), Keys::generate());
        let folded = member.sync_control().await.unwrap();
        assert!(folded.ranked, "the owner's @everyone switched the community at genesis");
        assert_eq!(folded.metadata.as_ref().unwrap().name, "Lynch Park");
        // Vector authenticates the invite's root by the OWNER's metadata edition
        // at the community's own coordinate, and refuses the join without one.
        let cid_hex = joined.membership.community_id.clone();
        let control_stream = joined.membership.current_control_stream();
        let owner_genesis = relay.published().iter().filter_map(|w| concord::stream::open_plane_wrap(w, &control_stream, Plane::Control).ok()).filter_map(|o| concord::edition::parse_edition(o).ok()).any(|e| {
            e.vsk == kinds::VSK_METADATA && to_hex(&e.entity_id) == cid_hex && e.author == owner.public_key().to_hex() && e.version == 1
        });
        assert!(owner_genesis, "the owner signed the genesis metadata edition");
        // The anchor for imports from before the owner signed genesis: the
        // invite's root is the one this portal minted, and no other is.
        assert!(importer.minted_root(&cid_hex, &joined.membership.root).await.unwrap());
        assert!(!importer.minted_root(&cid_hex, &to_hex(&random32())).await.unwrap());
        let head = &folded.head_editions[&cid_hex];
        assert_eq!((head.version, head.author.as_str()), (1, owner.public_key().to_hex().as_str()), "with no icon to add, the op adds no edition to the owner's");
        // The emoji are the owner's to publish, from their own client to their own
        // relays: no pack goes out on the community's, neither the owner's nor a
        // public one from the op, so nothing there ties the owner to the import.
        let published = relay.published();
        assert!(published.iter().all(|e| e.kind != Kind::Custom(30030)), "the portal publishes no pack");
        assert!(cp.emoji_pack_address.is_none());
        // The op's Grant carries the staff write key, owner↔op pairwise, as
        // CORD-04 §3 requires of a staff-making Grant.
        let op_pk = cp.op_pk_hex.clone().unwrap();
        let wrap = folded.roster.grants.iter().find(|g| g.member == op_pk).and_then(|g| g.control_wrap.clone()).expect("the op Grant carries control_wrap");
        let conv = concord::derive::conversation_key(owner.secret_key(), &PublicKey::from_hex(&op_pk).unwrap());
        let plain = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, concord::nip44::decrypt_str(&conv, &wrap).unwrap()).unwrap();
        let (epoch, root) = concord::rekey::decode_control_wrap(&plain).unwrap();
        let derived = concord::derive::control_signer_group_key(&root, &joined.membership.id(), epoch).keys.public_key().to_hex();
        assert_eq!(Some(derived), joined.membership.control_pk.clone(), "the wrapped root derives to the plane's control_pk");
        let names: Vec<String> = member.channels().into_iter().map(|c| c.name).collect();
        // Uncategorized channels lead (the plan sorts them before every category),
        // a voice room keeps its name, and the private one is folded but unreadable
        // without its key.
        assert_eq!(names, ["Lounge", "news", "general"]);
        let by_name = |n: &str| folded.channels.values().find(|c| c.name == n).unwrap().clone();
        let (general, news, lounge) = (by_name("general"), by_name("news"), by_name("Lounge"));
        assert_eq!((general.topic.as_deref(), general.category.as_deref()), (Some("hi"), Some("Talk")));
        assert_eq!(lounge.view.as_deref(), Some("voice"));
        let op = cp.op_pk_hex.clone().unwrap();
        assert!(folded.roster.has(&op, ALL_MAPPED), "op holds the owner-granted Admin");
        let mods_role = folded.roster.roles.iter().find(|r| r.name == "Mods").unwrap();
        assert_eq!(mods_role.permissions, perm::MANAGE_MESSAGES | perm::PIN_MESSAGES);
        assert!(mods_role.display && mods_role.mentionable);
        assert!(folded.is_public(), "the owner's invite registry is live");
        let someone_else = Keys::generate().public_key().to_hex();
        assert!(!folded.roster.is_staff(&someone_else, &owner.public_key().to_hex()), "@everyone carries no staff bit");

        // #general follows the Category's overwrites: no reactions for @everyone.
        let talk = folded.categories.values().find(|c| c.name == "Talk").unwrap();
        assert_eq!(folded.roster.syncs.get(&general.channel_id_hex), Some(&talk.id_hex));
        let someone = Keys::generate().public_key().to_hex();
        let in_general = folded.channel_permissions(&someone, &general.channel_id_hex);
        assert_eq!((in_general & perm::ADD_REACTIONS, in_general & perm::SEND_MESSAGES), (0, perm::SEND_MESSAGES));

        // #news is read-only: restricted by a Writers ledger the importer minted,
        // whose writer key and certificate reached the owner.
        let ledger = folded.restricting_ledger(&news.channel_id_hex).expect("a Writers ledger restricts #news");
        let window = concord::writers::current_writer(ledger).unwrap();
        assert_eq!(folded.channel_permissions(&someone, &news.channel_id_hex) & perm::SEND_MESSAGES, 0);
        let news_id = hex32(&news.channel_id_hex).unwrap();
        let plane: StreamKey = (&joined.membership.access_plane(&news_id)).into();
        let writer_scope = to_hex(&concord::derive::writer_scope(&news_id));
        let delivery = relay
            .published()
            .iter()
            .filter(|e| e.pubkey == plane.pk)
            .filter_map(|e| concord::delivery::parse_delivery(&concord::stream::open_plane_wrap(e, &plane, Plane::Rekey).ok()?))
            .find(|d| d.scope_hex == writer_scope)
            .expect("the writer epoch's delivery");
        let owner_hex = owner.public_key().to_hex();
        let cert = &delivery.certs.iter().find(|(w, _)| *w == owner_hex).unwrap().1;
        assert!(concord::writers::verify_writer_cert(
            window.certifier.as_deref().unwrap(),
            &concord::writers::cert_digest(&joined.membership.id(), &news_id, 1, &owner.public_key().to_bytes()),
            cert
        ));
        let locator = concord::rekey::my_locator(&delivery.deliverer, &owner_hex, &writer_scope, 1).unwrap();
        let blob = delivery.blobs.iter().find(|b| b.locator == locator).unwrap();
        let plain = concord::rekey::open_blob(blob, owner.secret_key(), &PublicKey::from_hex(&op).unwrap()).unwrap();
        let secret = concord::rekey::decode_channel_blob(&plain, &concord::derive::writer_scope(&news_id), 1).unwrap();
        assert_eq!(concord::derive::channel_writer_group_key(&secret, &news_id, 1).pk_hex(), window.pk);

        // #mods is private and sealed: born at epoch 1 by a rotation whose blob
        // hands the owner the key that opens the seal.
        let mods = folded.channels.values().find(|c| c.private).unwrap();
        let sealed = mods.sealed.as_ref().expect("its metadata is sealed");
        let mods_id = hex32(&mods.channel_id_hex).unwrap();
        let address: StreamKey = (&concord::derive::channel_rekey_group_key(&joined.membership.root_key(), &mods_id, 1)).into();
        let rotation = relay
            .published()
            .iter()
            .filter(|e| e.pubkey == address.pk)
            .find_map(|e| concord::rekey::parse_rekey(&concord::stream::open_plane_wrap(e, &address, Plane::Rekey).ok()?).ok())
            .expect("the birth rotation");
        assert_eq!((rotation.new_epoch, rotation.prev_epoch), (1, 0));
        let set = &concord::rekey::group_rotations(vec![rotation])[0];
        assert_eq!(set.continues_from(0, &joined.membership.root_key()), concord::rekey::Continuity::Ok);
        let locator = concord::rekey::my_locator(&set.rotator, &owner_hex, &mods.channel_id_hex, 1).unwrap();
        let plain = concord::rekey::open_blob(set.find_blob(&locator).unwrap(), owner.secret_key(), &PublicKey::from_hex(&op).unwrap()).unwrap();
        let key = concord::rekey::decode_channel_blob(&plain, &mods_id, 1).unwrap();
        let opened = concord::channel_seal::open_channel_seal(sealed, &key, &mods_id).unwrap();
        assert_eq!((opened.metadata["name"].as_str(), opened.metadata["category"].as_str()), (Some("mods"), Some(talk.id_hex.as_str())));
        // The same key reaches the owner on the access plane, where Armada takes
        // a Private Channel it doesn't hold yet; the bridge's arrives there too.
        let owner_keys = Keys::new(owner.secret_key().clone());
        let owner_intake = bridge::key_intake::intake_access_keys(&relay, &owner_keys, &joined.membership, &folded).await;
        assert_eq!(owner_intake.learned, std::slice::from_ref(&mods.channel_id_hex));
        assert_eq!(owner_intake.community.private_channels[0].key, to_hex(&key));
        // Only the Mods Role and the bridge (ticked for mirroring) may view it.
        let mods_ow: Vec<_> = folded.roster.overwrites.iter().filter(|o| o.scope == mods.channel_id_hex).collect();
        assert!(mods_ow.iter().any(|o| o.target == concord::roles::OverwriteTarget::Role(mods_role.role_id.clone()) && o.allow & perm::VIEW_CHANNEL != 0));
        assert_eq!(folded.channel_permissions(&someone, &mods.channel_id_hex), 0);
        let bridge_pk: String = pool
            .get()
            .await
            .unwrap()
            .query_one("SELECT primary_pk FROM bridges WHERE discord_channel_id = $1", &[&format!("{p}22")])
            .await
            .unwrap()
            .get(0);
        assert_ne!(folded.channel_permissions(&bridge_pk, &mods.channel_id_hex) & perm::VIEW_CHANNEL, 0, "the bridge is let in by a member overwrite");

        // The op key can't hand the owner the staff key on the ranked Roster
        // (CORD-04 §3), so the pipeline publishes no Grant naming them...
        assert!(folded.roster.grants.iter().all(|g| g.member != owner_hex));
        assert!(row.staff_key_owed());
        assert!(!row.anchor_owed(), "the owner signed its genesis metadata");
        let owed = importer.staff_keys_owed(&owner_discord).await.unwrap();
        assert_eq!(owed, [(import_id.clone(), "Lynch Park".to_owned())], "the dashboard is told");

        // ...and the owner signs their own, as the browser does: open the
        // op→owner wrap, re-wrap it owner→owner, sign the Grant around it.
        let (offer_owner, offer_op, offer_wrap) = importer.staff_key_offer(&import_id, &owner_discord).await.unwrap();
        assert_eq!((offer_owner.as_str(), offer_op.as_str()), (owner_hex.as_str(), op_pk.as_str()));
        let from_op = concord::derive::conversation_key(owner.secret_key(), &PublicKey::from_hex(&op_pk).unwrap());
        let plain_b64 = concord::nip44::decrypt_str(&from_op, &offer_wrap).unwrap();
        let to_self = concord::derive::conversation_key(owner.secret_key(), &owner.public_key());
        let self_wrap = concord::nip44::encrypt_str(&to_self, &plain_b64).unwrap();
        assert!(importer.staff_key_template(&import_id, &owner_discord, "not base64!").await.is_err());
        let template = importer.staff_key_template(&import_id, &owner_discord, &self_wrap).await.unwrap();
        // Signed by anyone but the owner, or around another wrap, it is refused.
        assert!(importer.deliver_staff_key(&import_id, &owner_discord, &self_wrap, &sign(&template, &Keys::generate())).await.is_err());
        assert!(importer.deliver_staff_key(&import_id, &owner_discord, &offer_wrap, &sign(&template, &owner)).await.is_err());
        importer.deliver_staff_key(&import_id, &owner_discord, &self_wrap, &sign(&template, &owner)).await.unwrap();
        let (row, _) = importer.get(&import_id, &owner_discord).await.unwrap().unwrap();
        assert!(!row.staff_key_owed());
        assert!(importer.staff_key_offer(&import_id, &owner_discord).await.is_err(), "delivered once");
        assert!(importer.staff_keys_owed(&owner_discord).await.unwrap().is_empty());

        // It folds, and the owner opens it with their own key alone, as
        // Armada's staff-key watch does, to the plane's own control key.
        let refolded = member.sync_control().await.unwrap();
        let mine = refolded.roster.grants.iter().find(|g| g.member == owner_hex).expect("the owner's Grant folds");
        let plain = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, concord::nip44::decrypt_str(&to_self, mine.control_wrap.as_ref().unwrap()).unwrap()).unwrap();
        let (epoch, root) = concord::rekey::decode_control_wrap(&plain).unwrap();
        let derived = concord::derive::control_signer_group_key(&root, &joined.membership.id(), epoch).keys.public_key().to_hex();
        assert_eq!(Some(derived), joined.membership.control_pk.clone(), "the owner now holds the staff write key");
        assert!(refolded.roster.has(&op, ALL_MAPPED), "nothing the op holds moved");
        // `DUMP_IMPORT=path` writes what the import published, the owner's
        // staff-key Grant included, for tools/vectors/check-import.ts to fold
        // with Armada's own code.
        if let Ok(path) = std::env::var("DUMP_IMPORT") {
            let events: Vec<Value> = relay.published().iter().map(|e| serde_json::from_str(&e.as_json()).unwrap()).collect();
            let dump = json!({ "membership": joined.membership, "events": events, "owner_sk": owner.secret_key().to_secret_hex(), "op": op_pk });
            std::fs::write(path, dump.to_string()).unwrap();
        }

        // Both text channels were wired; the private one only because it was ticked.
        let bridges = pool
            .get()
            .await
            .unwrap()
            .query("SELECT discord_channel_id FROM bridges WHERE discord_guild_id = $1 ORDER BY discord_channel_id", &[&guild_id])
            .await
            .unwrap();
        assert_eq!(bridges.iter().map(|r| r.get::<_, String>(0)).collect::<Vec<_>>(), [format!("{p}21"), format!("{p}22")]);

        // Later, the channel map adds a channel to the community it imported.
        let cid = row.community_id.clone().unwrap();
        assert_eq!(importer.import_for_community(&cid, &owner_discord).await.unwrap().as_deref(), Some(import_id.as_str()));
        assert_eq!(importer.import_for_community(&cid, "someone-else").await.unwrap(), None);
        let made = importer.create_channels(&import_id, &[("from-discord".into(), Some("Talk".into()))]).await.unwrap();
        let after = member.sync_control().await.unwrap();
        let added = member.channel(&made[0]).expect("a member sees the new channel");
        assert_eq!((added.name.as_str(), added.category.as_deref(), added.private), ("from-discord", Some("Talk"), false));
        // It takes the Category's rules, as #general does, and sorts last in it.
        assert_eq!(after.roster.syncs.get(&made[0]), Some(&talk.id_hex));
        assert_eq!(after.channel_permissions(&someone, &made[0]) & perm::ADD_REACTIONS, 0);
        let in_talk: Vec<String> = member.channels().into_iter().filter(|c| c.category.as_deref() == Some("Talk")).map(|c| c.name).collect();
        assert_eq!(in_talk, ["general", "from-discord"]);

        // The owner refounds the community, as a ban would; the op is staff, so
        // its blob carries the new staff key. A channel the map adds afterwards
        // goes to the new root's Control Plane, where members now read.
        let refounded = refound_with_staff(&relay, &owner, &joined.membership, &PublicKey::from_hex(&op_pk).unwrap());
        let made = importer.create_channels(&import_id, &[("after-refounding".into(), None)]).await.unwrap();
        let reader = ConcordClient::new(refounded.clone(), Arc::new(relay.clone()), Keys::generate());
        reader.sync_control().await.unwrap();
        assert!(reader.channel(&made[0]).is_some(), "the new channel folds at the new root");
        let new_plane = refounded.control_pk.clone().unwrap();
        let landed = relay.published().iter().any(|w| w.pubkey.to_hex() == new_plane);
        assert!(landed, "published on the new epoch's Control Plane");

        let db = pool.get().await.unwrap();
        db.execute("DELETE FROM bridges WHERE discord_guild_id = $1", &[&guild_id]).await.unwrap();
        db.execute("DELETE FROM imports WHERE discord_guild_id = $1", &[&guild_id]).await.unwrap();
        db.execute("DELETE FROM guild_community_secrets WHERE discord_guild_id = $1", &[&guild_id]).await.unwrap();
    }

    #[tokio::test]
    async fn the_owner_anchors_an_import_from_before_they_signed_its_genesis() {
        let Some(pool) = test_pool().await else { return };
        let guild_id = format!("8{}", std::process::id());
        let owner_discord = format!("test-anchor-{}", std::process::id());
        let relay = MemoryRelay::new();
        let env = crate::env::PortalEnv::from_env(|k| match k {
            "PORTAL_SEAL_KEY" => Some(SEAL_KEY.into()),
            "DATABASE_URL" => Some("postgres://unused".into()),
            "INVITE_BASE_URL" => Some("https://armada.example".into()),
            _ => None,
        })
        .unwrap();
        let wire = relay.clone();
        let io = ImporterIo {
            relays: Arc::new(move |_| Arc::new(wire.clone()) as Arc<dyn RelayLike>),
            history: Arc::new(|_, _| Box::pin(async { Ok(Some(vec![])) })),
            vet_relays: Arc::new(|_| Box::pin(async { Ok(()) })),
            publish_retry: Duration::from_millis(5),
            blobs: Arc::new(NoBlobs),
        };
        let importer = Importer::new(pool.clone(), env, FakeHost::new(&pool, &relay), io);
        let plan = build_import_plan(&snapshot(&guild_id, &guild_id));
        let import_id: String = pool
            .get()
            .await
            .unwrap()
            .query_one(
                "INSERT INTO imports (owner_discord_id, discord_guild_id, plan) VALUES ($1, $2, $3) RETURNING import_id::text",
                &[&owner_discord, &guild_id, &plan_json(&plan)],
            )
            .await
            .unwrap()
            .get(0);
        let owner = Keys::generate();
        let body = PrepareBody { owner_salt: None, owner_npub: Some(owner.public_key().to_bech32().unwrap()), relays: Some(vec!["wss://relay.test".into()]), channels: None };
        let templates = importer.prepare(&import_id, &owner_discord, body).await.unwrap().templates;
        // Prepared as before the owner signed genesis metadata: only the op's is published.
        pool.get()
            .await
            .unwrap()
            .execute("UPDATE imports SET plan = jsonb_set(plan, '{checkpoints,ownerMetadataHashHex}', 'null') WHERE import_id = ($1::text)::uuid", &[&import_id])
            .await
            .unwrap();
        let signed = ConfirmBody { signed_events: Some(templates.iter().map(|t| sign(&t.template, &owner)).collect()), ..Default::default() };
        importer.confirm(&import_id, &owner_discord, signed).await.unwrap();
        for _ in 0..200 {
            let (row, _) = importer.get(&import_id, &owner_discord).await.unwrap().unwrap();
            if row.status == "done" || row.status == "failed" {
                assert_eq!(row.status, "done", "{:?}", row.status_detail);
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let (row, invite) = importer.get(&import_id, &owner_discord).await.unwrap().unwrap();
        assert!(row.anchor_owed());
        let cid = row.community_id.clone().unwrap();
        assert_eq!(importer.anchors_owed(&owner_discord).await.unwrap(), [(import_id.clone(), "Lynch Park".to_owned(), cid)], "the dashboard and Armada are told");

        // A joiner's client refuses the import's own invite (CORD-05 §1).
        let joined = bridge::client::resolve_invite(&invite.unwrap(), &relay).await.unwrap();
        let member = ConcordClient::new(joined.membership.clone(), Arc::new(relay.clone()), Keys::generate());
        let before = member.sync_control().await.unwrap();
        assert_eq!(member.root_verdict(), RootVerdict::Forged);

        let template = importer.anchor_template(&import_id, &owner_discord).await.unwrap().expect("the owner's edition to sign");
        assert!(importer.deliver_anchor(&import_id, &owner_discord, &sign(&template, &Keys::generate())).await.is_err(), "signed by anyone else, it is refused");
        importer.deliver_anchor(&import_id, &owner_discord, &sign(&template, &owner)).await.unwrap();
        let (row, _) = importer.get(&import_id, &owner_discord).await.unwrap().unwrap();
        assert!(!row.anchor_owed());
        assert!(importer.anchors_owed(&owner_discord).await.unwrap().is_empty());

        // Now it authenticates, on the owner's next version of the metadata, unchanged.
        let after = member.sync_control().await.unwrap();
        assert_eq!(member.root_verdict(), RootVerdict::Anchored);
        let cid_hex = joined.membership.community_id.clone();
        let (was, head) = (&before.head_editions[&cid_hex], &after.head_editions[&cid_hex]);
        assert_eq!((head.author.as_str(), head.version), (owner.public_key().to_hex().as_str(), was.version + 1));
        assert_eq!(head.content, was.content, "nothing a member sees changes");

        let db = pool.get().await.unwrap();
        db.execute("DELETE FROM bridges WHERE discord_guild_id = $1", &[&guild_id]).await.unwrap();
        db.execute("DELETE FROM imports WHERE discord_guild_id = $1", &[&guild_id]).await.unwrap();
        db.execute("DELETE FROM guild_community_secrets WHERE discord_guild_id = $1", &[&guild_id]).await.unwrap();
    }

    /// The owner refounds `from` to its next epoch with a staff blob (CORD-06
    /// §1: 136 bytes, the new staff key appended) for `staff`, and returns the
    /// owner's view at the new root.
    fn refound_with_staff(relay: &MemoryRelay, owner: &Keys, from: &Membership, staff: &PublicKey) -> Membership {
        use base64::Engine;
        use concord::derive::{base_rekey_group_key, control_signer_group_key, conversation_key, epoch_key_commitment};
        let (cid, next) = (from.id(), from.root_epoch + 1);
        let (new_root, new_control_root) = (random32(), random32());
        let control_pk = control_signer_group_key(&new_control_root, &cid, next).keys.public_key();
        let mut plain = vec![0u8; 32];
        plain.extend_from_slice(&next.to_be_bytes());
        plain.extend_from_slice(&new_root);
        plain.extend_from_slice(&control_pk.to_bytes());
        plain.extend_from_slice(&new_control_root);
        let plain = base64::engine::general_purpose::STANDARD.encode(plain);
        let owner_hex = owner.public_key().to_hex();
        let scope = concord::rekey::ROOT_SCOPE_HEX;
        let conv = conversation_key(owner.secret_key(), staff);
        let locator = concord::rekey::my_locator(&owner_hex, &staff.to_hex(), scope, next).unwrap();
        let blobs = json!([{ "locator": locator, "wrapped": concord::nip44::encrypt_str(&conv, &plain).unwrap() }]);
        let tags = vec![
            vec!["scope".to_string(), scope.to_string()],
            vec!["newepoch".into(), next.to_string()],
            vec!["prevepoch".into(), from.root_epoch.to_string()],
            vec!["prevcommit".into(), to_hex(&epoch_key_commitment(from.root_epoch, &from.root_key()))],
            vec!["chunk".into(), "1".into(), "1".into()],
        ];
        let ms = now_ms();
        let rumor = concord::rumor::Rumor::new(kinds::REKEY, blobs.to_string(), tags, &owner_hex, Some(ms), None);
        let address: StreamKey = (&base_rekey_group_key(&from.root_key(), &cid, next)).into();
        relay.inject(seal_and_wrap(&rumor, Plane::Rekey, &address, owner, WrapOptions::default()).unwrap());
        let mut after = from.clone();
        for r in &mut after.held_roots {
            r.retired_at.get_or_insert(ms / 1000);
        }
        after.held_roots.insert(
            0,
            concord::community::HeldRoot { epoch: next, key: to_hex(&new_root), control_pk: Some(control_pk.to_hex()), retired_at: None, refounder: Some(owner_hex) },
        );
        after.root = to_hex(&new_root);
        after.root_epoch = next;
        after.control_pk = Some(control_pk.to_hex());
        after.control_root = Some(to_hex(&new_control_root));
        after
    }

    #[tokio::test]
    async fn history_checkpoints_overlay_the_plan_until_it_is_next_written() {
        let Some(pool) = test_pool().await else { return };
        let guild_id = format!("8{}", std::process::id());
        let env = crate::env::PortalEnv::from_env(|k| match k {
            "PORTAL_SEAL_KEY" => Some(SEAL_KEY.into()),
            "DATABASE_URL" => Some("postgres://unused".into()),
            _ => None,
        })
        .unwrap();
        let io = ImporterIo {
            relays: Arc::new(|_| Arc::new(MemoryRelay::new()) as Arc<dyn RelayLike>),
            history: Arc::new(|_, _| Box::pin(async { Ok(Some(vec![])) })),
            vet_relays: Arc::new(|_| Box::pin(async { Ok(()) })),
            publish_retry: Duration::from_millis(5),
            blobs: Arc::new(NoBlobs),
        };
        let importer = Importer::new(pool.clone(), env, FakeHost::new(&pool, &MemoryRelay::new()), io);
        let mut plan = build_import_plan(&snapshot(&guild_id, &guild_id));
        let channel = format!("{guild_id}21");
        let import_id: String = pool
            .get()
            .await
            .unwrap()
            .query_one(
                "INSERT INTO imports (owner_discord_id, discord_guild_id, plan) VALUES ('test-progress', $1, $2) RETURNING import_id::text",
                &[&guild_id, &plan_json(&plan)],
            )
            .await
            .unwrap()
            .get(0);
        let read = async |importer: &Importer| {
            let plan = importer.row(&import_id, None).await.unwrap().unwrap().plan;
            let c = plan.channels.into_iter().find(|c| c.discord_id == channel).unwrap();
            (c.history_imported, c.history_cursor)
        };

        importer.save_progress(&import_id, &channel, 20, "120").await.unwrap();
        importer.save_progress(&import_id, &channel, 40, "140").await.unwrap();
        assert_eq!(read(&importer).await, (Some(40), Some("140".into())));
        let stored: Value = pool.get().await.unwrap().query_one("SELECT plan FROM imports WHERE import_id = ($1::text)::uuid", &[&import_id]).await.unwrap().get(0);
        assert!(stored.to_string().len() > 100 && !stored.to_string().contains("\"140\""), "a checkpoint leaves the plan alone");

        // A re-run resets progress in the plan; a stale checkpoint must not undo that.
        let c = plan.channels.iter_mut().find(|c| c.discord_id == channel).unwrap();
        (c.history_imported, c.history_cursor) = (Some(0), None);
        importer.save_plan(&import_id, &plan).await.unwrap();
        assert_eq!(read(&importer).await, (Some(0), None));

        pool.get().await.unwrap().execute("DELETE FROM imports WHERE import_id = ($1::text)::uuid", &[&import_id]).await.unwrap();
    }

    /// A server whose Staff category only Mods see, and which its channels follow.
    fn staffed(guild_id: &str) -> crate::discord_rest::GuildSnapshot {
        let staff = json!([{ "id": guild_id, "type": 0, "allow": "0", "deny": "1024" }, { "id": "11", "type": 0, "allow": "3072", "deny": "0" }]);
        let in_staff = |n: u32, name: &str| json!({ "id": format!("{guild_id}{n}"), "name": name, "type": 0, "position": n, "parent_id": format!("{guild_id}20"), "permission_overwrites": staff });
        serde_json::from_value(json!({
            "guild": {
                "id": guild_id, "name": "Staffed", "icon": null, "approximate_member_count": 12,
                "roles": [
                    { "id": guild_id, "name": "@everyone", "permissions": "68673", "color": 0, "hoist": false, "position": 0, "managed": false },
                    { "id": "11", "name": "Mods", "permissions": "8192", "color": 255, "hoist": true, "position": 2, "managed": false, "mentionable": true },
                ],
                "emojis": [],
            },
            "channels": [
                { "id": format!("{guild_id}20"), "name": "Staff", "type": 4, "position": 0, "permission_overwrites": staff },
                in_staff(21, "staff-chat"),
                in_staff(22, "staff-notes"),
                in_staff(23, "staff-only"),
                { "id": format!("{guild_id}24"), "name": "general", "type": 0, "position": 1 },
            ],
        }))
        .unwrap()
    }

    /// A channel, by its number, whose bridge doesn't start, and why.
    type Failing = (u32, fn() -> anyhow::Error);

    /// An import of [`staffed`], signed and under way, with a bridge for each `bridged` channel.
    struct Staffed {
        importer: Arc<Importer>,
        host: Arc<FakeHost>,
        relay: MemoryRelay,
        pool: Pool,
        guild_id: String,
        import_id: String,
    }

    impl Staffed {
        async fn import(pool: &Pool, guild_id: String, bridged: &[u32], failing: &[Failing]) -> Staffed {
            let relay = MemoryRelay::new();
            relay.gate_giftwraps();
            let env = crate::env::PortalEnv::from_env(|k| match k {
                "PORTAL_SEAL_KEY" => Some(SEAL_KEY.into()),
                "DATABASE_URL" => Some("postgres://unused".into()),
                "INVITE_BASE_URL" => Some("https://armada.example".into()),
                _ => None,
            })
            .unwrap();
            let wire = relay.clone();
            let io = ImporterIo {
                relays: Arc::new(move |_| Arc::new(wire.clone()) as Arc<dyn RelayLike>),
                history: Arc::new(|_, _| Box::pin(async { Ok(Some(vec![])) })),
                vet_relays: Arc::new(|_| Box::pin(async { Ok(()) })),
                publish_retry: Duration::from_millis(5),
                blobs: Arc::new(NoBlobs),
            };
            let host = FakeHost::new(pool, &relay);
            *lock(&host.failing) = failing.iter().map(|(n, why)| (format!("{guild_id}{n}"), *why)).collect();
            let importer = Importer::new(pool.clone(), env, host.clone(), io);
            let import_id: String = pool
                .get()
                .await
                .unwrap()
                .query_one(
                    "INSERT INTO imports (owner_discord_id, discord_guild_id, plan) VALUES ($1, $1, $2) RETURNING import_id::text",
                    &[&guild_id, &plan_json(&build_import_plan(&staffed(&guild_id)))],
                )
                .await
                .unwrap()
                .get(0);
            let owner = Keys::generate();
            let toggles = (21..=24).map(|n| ChannelToggle { discord_id: format!("{guild_id}{n}"), bridge: Some(bridged.contains(&n)), ..Default::default() });
            let body = PrepareBody {
                owner_npub: Some(owner.public_key().to_hex()),
                relays: Some(vec!["wss://relay.test".into()]),
                channels: Some(toggles.collect()),
                owner_salt: None,
            };
            let templates = importer.prepare(&import_id, &guild_id, body).await.unwrap().templates;
            let signed = ConfirmBody { signed_events: Some(templates.iter().map(|t| sign(&t.template, &owner)).collect()), ..Default::default() };
            importer.confirm(&import_id, &guild_id, signed).await.unwrap();
            Staffed { importer, host, relay, pool: pool.clone(), guild_id, import_id }
        }

        /// The import once it ended.
        async fn ended(&self) -> ImportRow {
            for _ in 0..400 {
                let row = self.importer.row(&self.import_id, None).await.unwrap().unwrap();
                if matches!(row.status.as_str(), "done" | "failed") && self.importer.active_count() == 0 {
                    return row;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            panic!("the import didn't end");
        }

        /// Each bridge there is into a channel, by the channel's number.
        async fn bridges(&self) -> Vec<(u32, String)> {
            let rows = self.pool.get().await.unwrap().query("SELECT discord_channel_id, bridge_id::text FROM bridges WHERE discord_guild_id = $1 ORDER BY discord_channel_id, created_at", &[&self.guild_id]).await.unwrap();
            rows.iter().map(|r| (r.get::<_, String>(0)[self.guild_id.len()..].parse().unwrap(), r.get(1))).collect()
        }

        /// The community as a member who joined by the import's invite reads it, and the ids
        /// of its channels.
        async fn read(&self, row: &ImportRow) -> (Arc<FoldedControl>, impl Fn(u32) -> String + use<>) {
            let invite = unseal(SEAL_KEY, row.invite_url_sealed.as_deref().unwrap()).unwrap();
            let joined = bridge::client::resolve_invite(&invite, &self.relay).await.unwrap().membership;
            let folded = ConcordClient::new(joined, Arc::new(self.relay.clone()), Keys::generate()).sync_control().await.unwrap();
            let (channels, guild_id) = (row.plan.channels.clone(), self.guild_id.clone());
            let id = move |n: u32| channels.iter().find(|c| c.discord_id == format!("{guild_id}{n}")).unwrap().channel_id_hex.clone().unwrap();
            (folded, id)
        }

        async fn clean_up(&self) {
            let db = self.pool.get().await.unwrap();
            db.execute("DELETE FROM bridges WHERE discord_guild_id = $1", &[&self.guild_id]).await.unwrap();
            db.execute("DELETE FROM imports WHERE discord_guild_id = $1", &[&self.guild_id]).await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_bridge_is_let_into_a_private_channel_that_followed_its_category_and_into_no_other() {
        let Some(pool) = test_pool().await else { return };
        let import = Staffed::import(&pool, format!("10{}", std::process::id()), &[21, 22, 24], &[]).await;
        let row = import.ended().await;
        assert_eq!((row.status.as_str(), row.status_detail.as_deref()), ("done", None));
        assert_eq!(import.bridges().await.iter().map(|(n, _)| *n).collect::<Vec<_>>(), [21, 22, 24]);
        assert!(row.plan.channels.iter().all(|c| c.bridge_skipped.is_none()));

        let (folded, id) = import.read(&row).await;
        let bot = import.host.bot.public_key().to_hex();
        let sees = |who: &str, n: u32| folded.channel_permissions(who, &id(n)) & perm::VIEW_CHANNEL != 0;
        assert_eq!([21, 22, 23].map(|n| sees(&bot, n)), [true, true, false], "it is let into what is bridged alone");
        // The Mods, whom only the category names, may do there what they may in what follows it.
        let mods = folded.roster.roles.iter().find(|r| r.name == "Mods").unwrap();
        let may = [21, 22, 23].map(|n| folded.roster.role_channel_permissions(mods, &id(n), true));
        assert!(may[0] & perm::VIEW_CHANNEL != 0 && may.iter().all(|p| *p == may[0]), "{may:?}");
        assert!(!sees(&Keys::generate().public_key().to_hex(), 21));
        let staff = folded.categories.values().find(|c| c.name == "Staff").unwrap();
        assert_eq!(folded.roster.syncs, HashMap::from([(id(23), staff.id_hex.clone())]));
        import.clean_up().await;
    }

    #[tokio::test]
    async fn a_bridge_that_does_not_start_is_left_to_the_portal_and_stops_no_other() {
        let Some(pool) = test_pool().await else { return };
        let unread: Failing = (21, || ChannelNotFound.into());
        let import = Staffed::import(&pool, format!("11{}", std::process::id()), &[21, 22, 24], &[unread]).await;
        let row = import.ended().await;
        let bridges = import.bridges().await;
        assert_eq!((row.status.as_str(), bridges.len()), ("done", 3));
        assert_eq!(*lock(&import.host.left), std::slice::from_ref(&bridges[0].1));
        let of = |name: &str| row.plan.channels.iter().find(|c| c.name == name).unwrap();
        assert!(of("staff-chat").bridge_id.is_none() && of("staff-chat").bridge_skipped.is_some());
        assert!([of("staff-notes"), of("general")].iter().all(|c| c.bridge_id.is_some() && c.bridge_skipped.is_none()));
        import.clean_up().await;

        // What would stop every other too stops the import, whose retry goes on with the
        // bridge it made. #general, in no category, comes before #staff-chat.
        let offline: Failing = (21, || anyhow::anyhow!("no relay answered"));
        let import = Staffed::import(&pool, format!("12{}", std::process::id()), &[21, 22, 24], &[offline]).await;
        let row = import.ended().await;
        assert_eq!((row.status.as_str(), row.status_detail.as_deref()), ("failed", Some("no relay answered")));
        let [chat, general] = import.bridges().await.try_into().unwrap();
        assert_eq!((chat.0, general.0), (21, 24));
        assert_eq!(*lock(&import.host.left), std::slice::from_ref(&chat.1));
        lock(&import.host.failing).clear();
        import.importer.retry(&import.import_id, &import.guild_id).await.unwrap();
        let row = import.ended().await;
        assert_eq!(row.status, "done");
        let [chat_now, notes, general_now] = import.bridges().await.try_into().unwrap();
        assert_eq!((chat_now, notes.0, general_now), (chat, 22, general));
        assert!(row.plan.channels.iter().all(|c| c.bridge_skipped.is_none()));
        import.clean_up().await;
    }

    #[test]
    fn parses_npubs_and_hex_owners() {
        let k = Keys::generate();
        assert_eq!(parse_admin_pubkey(&k.public_key().to_bech32().unwrap()), Some(k.public_key().to_hex()));
        assert_eq!(parse_admin_pubkey(&k.public_key().to_hex().to_uppercase()), Some(k.public_key().to_hex()));
        assert_eq!(parse_admin_pubkey("nsec1nope"), None);
    }
}
