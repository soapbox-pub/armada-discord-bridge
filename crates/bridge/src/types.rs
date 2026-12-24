//! The transport-agnostic shapes the router speaks: Discord events as the
//! gateway or REST history delivers them, and the mapping rows that tie a
//! Discord message to a Concord rumor. Twilight types never cross into the
//! router; the adapter converts at the edge.

use crate::imeta::COVERED;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChannelLink {
    pub discord_guild_id: String,
    pub discord_channel_id: String,
    pub community_id: String,
    pub concord_channel_id_hex: String,
    pub enabled: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiscordUserRef {
    pub id: String,
    /// Server nickname if known, else the global display name, else the username.
    pub display: String,
    pub avatar_url: Option<String>,
    pub bot: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiscordAttachmentIn {
    pub url: String,
    pub filename: Option<String>,
    /// Covered until its reader uncovers it.
    pub covered: bool,
}

impl DiscordAttachmentIn {
    /// An attachment as Discord describes it: covered if its flags say so, or its
    /// name as they used to.
    pub fn new(url: &str, filename: &str, flags: u64) -> Self {
        const IS_SPOILER: u64 = 1 << 3;
        let covered = flags & IS_SPOILER != 0 || filename.starts_with(COVERED);
        DiscordAttachmentIn { url: url.to_owned(), filename: Some(filename).filter(|name| !name.is_empty()).map(str::to_owned), covered }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiscordMentionIn {
    pub id: String,
    pub display: String,
}

/// An unfurled embed; GIF-picker messages hide the real media URL here.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EmbedIn {
    pub url: Option<String>,
    pub media_url: Option<String>,
}

impl EmbedIn {
    /// Discord's embed of `kind`, with its video, image and thumbnail. Only a
    /// GIF's (`gifv`) media stands for its link: any other embed's is a preview
    /// of a page, and putting it in the link's place would lose the link.
    pub fn new(kind: &str, url: Option<String>, media: [Option<&str>; 3]) -> EmbedIn {
        let is_gif = |u: &&str| {
            let path = u.split(['?', '#']).next().unwrap_or_default();
            path.len() >= 4 && path.as_bytes()[path.len() - 4..].eq_ignore_ascii_case(b".gif")
        };
        let mut media = media.into_iter().flatten().filter(|u| kind == "gifv" && !u.is_empty());
        // An actual .gif first, so Armada shows it moving.
        let media_url = media.clone().find(is_gif).or_else(|| media.next()).map(str::to_owned);
        EmbedIn { url, media_url }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiscordInboundMessage {
    pub id: String,
    pub channel_id: String,
    pub guild_id: String,
    pub author: DiscordUserRef,
    pub content: String,
    pub attachments: Vec<DiscordAttachmentIn>,
    pub mentions: Vec<DiscordMentionIn>,
    pub embeds: Vec<EmbedIn>,
    pub webhook_id: Option<String>,
    pub application_id: Option<String>,
    /// message_reference: the Discord message this one replies to.
    pub referenced_message_id: Option<String>,
    /// Original send time (epoch ms). Live gateway traffic omits it (now);
    /// history backfill sets it so the rumor carries the historical timestamp.
    pub timestamp_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscordMessageDelete {
    pub id: String,
    pub channel_id: String,
    pub guild_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscordEmoji {
    /// Unicode emoji have only a name; custom emoji carry an id.
    pub name: Option<String>,
    pub id: Option<String>,
    pub animated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscordReaction {
    pub message_id: String,
    pub channel_id: String,
    pub guild_id: String,
    pub emoji: DiscordEmoji,
    pub user: DiscordUserRef,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    Discord,
    Concord,
}

impl Origin {
    pub fn as_str(self) -> &'static str {
        match self {
            Origin::Discord => "discord",
            Origin::Concord => "concord",
        }
    }

    pub fn parse(s: &str) -> Option<Origin> {
        match s {
            "discord" => Some(Origin::Discord),
            "concord" => Some(Origin::Concord),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MessageMappingRow {
    pub discord_message_id: String,
    pub discord_channel_id: String,
    pub concord_rumor_id: String,
    pub concord_channel_id: String,
    pub community_id: String,
    pub origin: Origin,
    /// Discord user id (discord origin) or Concord pubkey hex (concord origin).
    pub author_ref: String,
    pub part_index: i32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReactionMappingRow {
    /// The kind 7 rumor id.
    pub rumor_id: String,
    /// The Discord message the reaction sits on.
    pub discord_message_id: String,
    /// Unicode emoji as-is, or `name:id` for a custom one (what the bot reacts with).
    pub emoji: String,
    pub origin: Origin,
    /// Discord user id or Concord pubkey of the reactor.
    pub author_ref: String,
}
