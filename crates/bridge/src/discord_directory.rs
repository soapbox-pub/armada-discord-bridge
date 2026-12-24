//! What the gateway has told us about the servers and text channels the bot is
//! in: their names, each channel's newest message id, and each server's emoji
//! and roles.
//!
//! Discord pushes all of it — a GUILD_CREATE per server on connect, then
//! updates — and a boot used to fetch the same facts over REST, three calls per
//! bridge (channel name, server name, catch-up), about 4,000 against the
//! global limit of 50 a second, every restart.
//!
//! Bounded on purpose (see the discord module on why there is no gateway
//! cache): one entry per server, text channel the bot can see, emoji and role,
//! removed when they go. No messages, users or members.

use std::collections::{HashMap, HashSet};

struct Channel {
    guild: u64,
    name: String,
    last_message_id: Option<u64>,
}

#[derive(Default)]
pub struct Directory {
    guilds: HashMap<u64, String>,
    channels: HashMap<u64, Channel>,
    /// server -> name -> an emoji anyone there may use: its id, and whether
    /// it's animated.
    emoji: HashMap<u64, HashMap<String, (u64, bool)>>,
    /// server -> role -> its name.
    roles: HashMap<u64, HashMap<u64, String>>,
    /// Servers READY listed whose GUILD_CREATE has not arrived yet.
    pending: HashSet<u64>,
}

impl Directory {
    /// READY: these servers' GUILD_CREATEs are on their way.
    pub fn expect(&mut self, guilds: impl IntoIterator<Item = u64>) {
        self.pending.extend(guilds.into_iter().filter(|g| !self.guilds.contains_key(g)));
    }

    /// GUILD_CREATE for a server that is unavailable (an outage): nothing more
    /// is coming for it now, so it no longer holds up [`Directory::is_loaded`].
    pub fn guild_unavailable(&mut self, guild: u64) {
        self.pending.remove(&guild);
    }

    /// GUILD_CREATE: the server's name and every text channel, replacing what
    /// was known (it arrives again after a re-identify).
    pub fn guild_created(&mut self, guild: u64, name: String, text_channels: impl IntoIterator<Item = (u64, String, Option<u64>)>) {
        self.pending.remove(&guild);
        self.guilds.insert(guild, name);
        let fresh: Vec<(u64, String, Option<u64>)> = text_channels.into_iter().collect();
        let keep: HashSet<u64> = fresh.iter().map(|(id, _, _)| *id).collect();
        self.channels.retain(|id, c| c.guild != guild || keep.contains(id));
        for (id, name, last) in fresh {
            self.channel_upserted(guild, id, name, last);
        }
    }

    /// GUILD_CREATE or GUILD_EMOJIS_UPDATE: all of a server's emoji. Of two
    /// with one name, the first listed keeps it.
    pub fn emoji_listed(&mut self, guild: u64, emoji: impl IntoIterator<Item = (String, u64, bool)>) {
        let mut by_name = HashMap::new();
        for (name, id, animated) in emoji {
            by_name.entry(name).or_insert((id, animated));
        }
        self.emoji.insert(guild, by_name);
    }

    /// GUILD_CREATE: all of a server's roles.
    pub fn roles_listed(&mut self, guild: u64, roles: impl IntoIterator<Item = (u64, String)>) {
        self.roles.insert(guild, roles.into_iter().collect());
    }

    /// A role was created or updated.
    pub fn role_upserted(&mut self, guild: u64, id: u64, name: String) {
        self.roles.entry(guild).or_default().insert(id, name);
    }

    pub fn role_removed(&mut self, guild: u64, id: u64) {
        if let Some(roles) = self.roles.get_mut(&guild) {
            roles.remove(&id);
        }
    }

    pub fn guild_renamed(&mut self, guild: u64, name: String) {
        if let Some(known) = self.guilds.get_mut(&guild) {
            *known = name;
        }
    }

    /// The bot left the server, or it was deleted.
    pub fn guild_removed(&mut self, guild: u64) {
        self.pending.remove(&guild);
        self.guilds.remove(&guild);
        self.emoji.remove(&guild);
        self.roles.remove(&guild);
        self.channels.retain(|_, c| c.guild != guild);
    }

    /// A text channel was created or updated. `last_message_id` only ever
    /// rises: an update can carry an older one than a message already seen.
    pub fn channel_upserted(&mut self, guild: u64, id: u64, name: String, last_message_id: Option<u64>) {
        let entry = self.channels.entry(id).or_insert(Channel { guild, name: String::new(), last_message_id: None });
        entry.guild = guild;
        entry.name = name;
        entry.last_message_id = entry.last_message_id.max(last_message_id);
    }

    /// Deleted, or no longer a text channel.
    pub fn channel_removed(&mut self, id: u64) {
        self.channels.remove(&id);
    }

    pub fn message_created(&mut self, channel: u64, message: u64) {
        if let Some(c) = self.channels.get_mut(&channel) {
            c.last_message_id = c.last_message_id.max(Some(message));
        }
    }

    pub fn channel_name(&self, channel: u64) -> Option<&str> {
        self.channels.get(&channel).map(|c| c.name.as_str())
    }

    pub fn guild_name(&self, guild: u64) -> Option<&str> {
        self.guilds.get(&guild).map(String::as_str)
    }

    pub fn emoji(&self, guild: u64, name: &str) -> Option<(u64, bool)> {
        self.emoji.get(&guild)?.get(name).copied()
    }

    pub fn role_name(&self, guild: u64, id: u64) -> Option<&str> {
        self.roles.get(&guild)?.get(&id).map(String::as_str)
    }

    /// The newest message the channel has had, as far as the gateway has said;
    /// `None` for a channel it has not described or one that never had any.
    pub fn last_message_id(&self, channel: u64) -> Option<u64> {
        self.channels.get(&channel)?.last_message_id
    }

    /// Whether the bot is in `guild`: known only once every server READY
    /// listed has been described, since a server not listed is not ours.
    pub fn has_guild(&self, guild: u64) -> Option<bool> {
        if self.guilds.contains_key(&guild) {
            return Some(true);
        }
        (self.is_loaded() && !self.guilds.is_empty()).then_some(false)
    }

    /// Whether every server READY listed has been described.
    pub fn is_loaded(&self) -> bool {
        self.pending.is_empty()
    }

    pub fn pending(&self) -> usize {
        self.pending.len()
    }

    pub fn len(&self) -> (usize, usize) {
        (self.guilds.len(), self.channels.len())
    }
}

#[cfg(test)]
mod tests {
    use super::Directory;

    fn loaded() -> Directory {
        let mut d = Directory::default();
        d.expect([1, 2]);
        d.guild_created(1, "One".into(), [(10, "general".into(), Some(100)), (11, "quiet".into(), None)]);
        d
    }

    #[test]
    fn describes_what_guild_create_said() {
        let d = loaded();
        assert_eq!(d.guild_name(1), Some("One"));
        assert_eq!(d.channel_name(10), Some("general"));
        assert_eq!(d.last_message_id(10), Some(100));
        assert_eq!(d.last_message_id(11), None);
        assert_eq!(d.channel_name(99), None);
    }

    #[test]
    fn is_loaded_once_every_expected_server_arrived_or_is_unavailable() {
        let mut d = loaded();
        assert!(!d.is_loaded());
        d.guild_unavailable(2);
        assert!(d.is_loaded());
        // A server already described is not waited for again on re-identify.
        d.expect([1]);
        assert!(d.is_loaded());
    }

    #[test]
    fn knows_the_bot_is_not_in_a_server_only_once_loaded() {
        let mut d = loaded();
        assert_eq!(d.has_guild(1), Some(true));
        assert_eq!(d.has_guild(3), None, "server 2 is still on its way");
        d.guild_created(2, "Two".into(), []);
        assert_eq!(d.has_guild(3), Some(false));
        assert_eq!(Directory::default().has_guild(3), None, "nothing described yet");
    }

    #[test]
    fn last_message_id_only_rises() {
        let mut d = loaded();
        d.message_created(10, 150);
        d.message_created(10, 120);
        assert_eq!(d.last_message_id(10), Some(150));
        // A channel update carrying an older id does not undo a newer message.
        d.channel_upserted(1, 10, "renamed".into(), Some(100));
        assert_eq!(d.last_message_id(10), Some(150));
        assert_eq!(d.channel_name(10), Some("renamed"));
        d.message_created(11, 5);
        assert_eq!(d.last_message_id(11), Some(5));
        // Messages in channels it does not describe (threads, DMs) add nothing.
        d.message_created(99, 7);
        assert_eq!(d.len(), (1, 2));
    }

    #[test]
    fn knows_a_servers_emoji_as_last_listed() {
        let mut d = loaded();
        d.emoji_listed(1, [("wave".into(), 5, false), ("wave".into(), 6, true), ("dance".into(), 7, true)]);
        assert_eq!((d.emoji(1, "wave"), d.emoji(1, "dance")), (Some((5, false)), Some((7, true))));
        assert_eq!((d.emoji(1, "Wave"), d.emoji(2, "wave")), (None, None));
        d.emoji_listed(1, [("dance".into(), 8, false)]);
        assert_eq!((d.emoji(1, "wave"), d.emoji(1, "dance")), (None, Some((8, false))));
        d.guild_removed(1);
        assert_eq!(d.emoji(1, "dance"), None);
    }

    #[test]
    fn knows_a_servers_roles() {
        let mut d = loaded();
        d.roles_listed(1, [(5, "Mods".into()), (6, "Bots".into())]);
        d.role_upserted(1, 5, "Moderators".into());
        d.role_removed(1, 6);
        assert_eq!((d.role_name(1, 5), d.role_name(1, 6), d.role_name(2, 5)), (Some("Moderators"), None, None));
        d.guild_removed(1);
        assert_eq!(d.role_name(1, 5), None);
    }

    #[test]
    fn forgets_what_goes_away() {
        let mut d = loaded();
        d.channel_removed(11);
        assert_eq!(d.channel_name(11), None);
        // A fresh GUILD_CREATE drops channels it no longer lists.
        d.guild_created(1, "One".into(), [(12, "new".into(), None)]);
        assert_eq!(d.channel_name(10), None);
        assert_eq!(d.channel_name(12), Some("new"));
        d.guild_removed(1);
        assert_eq!(d.len(), (0, 0));
    }
}
