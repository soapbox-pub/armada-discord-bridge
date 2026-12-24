//! Message text between Discord and Concord: files as their links, custom emoji as
//! shortcodes, mentions as names, and what is too long for one message in parts.
//!
//! Lengths here are UTF-16 code units, the way Discord (and the TS bridge)
//! count them, but no cut ever lands inside a character.

use std::ops::Range;
use std::sync::LazyLock;

use concord::chat;
use concord::markdown::is_space;
use concord::media::without_links;
use concord::reader::{ESCAPED, tokens};
use nostr::nips::nip19::{FromBech32, Nip19Profile};
use nostr::prelude::PublicKey;
use regex::Regex;

use crate::markup::{custom_emoji, literal, turns_text};
use crate::reader::{Read, surely_hides};
use crate::spoilers::{all_hidden, ends_in_escape, hide_natively, hide_on_armada};
use crate::types::DiscordInboundMessage;

/// Keep well under the 65,535-byte NIP-44 plaintext cap (multi-layer overhead). What
/// Discord takes is far shorter.
pub const CONCORD_MAX_CHARS: usize = 60_000;

/// Discord hard limit for webhook/bot message content.
pub const DISCORD_MAX_CHARS: usize = 2_000;

/// The command a plain `/command` message names, lowercased; "/" alone is not one.
pub fn parse_bot_command(content: &str) -> Option<String> {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^/([a-z][a-z0-9-]*)\b").unwrap());
    RE.captures(content.trim()).map(|c| c[1].to_lowercase())
}

/// The embed media URL that will REPLACE the whole content, or `None` when
/// the text is left alone.
///
/// GIF-picker sends (Tenor, Klipy) put a provider PAGE url in the content and
/// hide the real media behind Discord's embed; Armada only inlines direct
/// media, so the substitution below swaps it in.
///
/// Public because the router has to attach an `imeta` tag naming EXACTLY the
/// URL that ends up in the content, and Armada keys its imeta map on the URL
/// string byte-for-byte. Two copies of this condition drift, and a drifted copy
/// is worse than none: the inline URL reads as untagged AND a duplicate embed
/// gets appended from the orphaned tag.
pub fn substituted_embed_media(msg: &DiscordInboundMessage) -> Option<&str> {
    static BARE_URL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^https?://\S+$").unwrap());
    let bare = msg.content.trim();
    if !BARE_URL.is_match(bare) {
        return None;
    }
    msg.embeds
        .iter()
        .find(|e| e.url.as_deref() == Some(bare) && e.media_url.as_deref().is_some_and(|m| !m.is_empty()))
        .and_then(|e| e.media_url.as_deref())
}

/// What a message on Discord names by its id.
#[derive(Clone, Copy)]
pub enum Named<'a> {
    Channel(&'a str),
    Role(&'a str),
}

/// Discord markup -> Concord plain text: who and what it names by name, where that isn't
/// code, and its attachments as their links, one per line. `name_of` has a channel's and a
/// role's name.
pub fn discord_to_concord(msg: &DiscordInboundMessage, name_of: impl Fn(Named) -> Option<String>) -> String {
    // `<@id>` or `<@!id>`, `<@&id>`, `<#id>`, `</command:id>`, `<:name:id>` or
    // `<a:name:id>`, and `<t:unix>` or `<t:unix:style>`, or a symbol after a backslash, which
    // is none of those. ASCII classes throughout: JS `\d` and `\w` are ASCII-only, Rust's are not.
    static NAMED: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\\(?P<escaped>[^A-Za-z0-9\s])|<(?:@!?(?P<user>[0-9]+)|@&(?P<role>[0-9]+)|#(?P<channel>[0-9]+)|(?P<command>/[^<>:\n]{1,100}):[0-9]+|a?:[A-Za-z0-9_]+:(?P<emoji>[0-9]+)|(?P<time>t:-?[0-9]+(?::[A-Za-z])?))>").unwrap()
    });
    let emoji = custom_emoji(&msg.content);
    let named = |said: &str| {
        let (mut out, mut last) = (String::with_capacity(said.len()), 0);
        for found in NAMED.captures_iter(said) {
            let part = |group| found.name(group).map(|found| found.as_str());
            let name = if let Some(symbol) = part("escaped") {
                // Armada shows the backslash before any other.
                (!symbol.contains(|c| ESCAPED.contains(c))).then(|| symbol.to_owned())
            } else if let Some(id) = part("user") {
                msg.mentions.iter().find(|m| m.id == id).map(|m| format!("@{}", literal(&m.display)))
            } else if let Some(id) = part("role") {
                name_of(Named::Role(id)).map(|name| format!("@{}", literal(&name)))
            } else if let Some(id) = part("channel") {
                name_of(Named::Channel(id)).map(|name| format!("#{}", literal(&name)))
            } else if let Some(id) = part("emoji") {
                emoji.iter().find(|emoji| emoji.id == id).map(|emoji| format!(":{}:", emoji.code))
            } else if part("time").is_some() {
                // Which is written out only once all is.
                found.get(0).map(|code| code.as_str().to_owned())
            } else {
                part("command").map(literal)
            };
            let (Some(name), Some(at)) = (name, found.get(0)) else { continue };
            out.push_str(&said[last..at.start()]);
            if part("escaped").is_none() && is_in_address(&out, if part("time").is_some() { "0" } else { &name }) {
                out.push(' ');
            }
            // Its first colon would end one begun before it, as in `12:30:cat:`.
            if part("emoji").is_some() && out.trim_end_matches(|c: char| c.is_ascii_alphanumeric() || "_-".contains(c)).ends_with(':') && !out.ends_with(':') {
                out.push('\u{200B}');
            }
            out.push_str(&name);
            last = at.end();
        }
        out + &said[last..]
    };

    let text = substituted_embed_media(msg).unwrap_or(&msg.content).trim_end();
    let cut = (utf16_len(text) > CONCORD_MAX_CHARS).then(|| format!("{}…", &text[..utf16_prefix(text, CONCORD_MAX_CHARS - 1)]));
    // A covered one goes first, where no `||` of the text can be taken for one of its own.
    let links = |covered| msg.attachments.iter().filter(move |a| a.covered == covered && !a.url.is_empty()).map(|a| a.url.replace('|', "%7C"));
    let covered: Vec<_> = links(true).map(|url| format!("||{url}||")).collect();
    let plain: Vec<_> = links(false).collect();
    hide_on_armada(cut.as_deref().unwrap_or(text), named, &covered.join("\n"), &plain.join("\n"))
}

/// A Concord message's text -> Discord markup: without the `links` to what goes with it as
/// a file, and with members by name, where that isn't code. It may be `loose`
/// ([`concord::drawn::is_loose`]). `name` has a member's by their key in hex.
pub fn concord_to_discord(text: &str, links: &[String], loose: bool, name: impl Fn(&str) -> Option<String>) -> String {
    let action = chat::action(text);
    let text = without_links(action.unwrap_or(text), links.iter().map(String::as_str), loose);
    let text = hide_natively(&text, loose, |said| with_names(said, &name));
    if action.is_some() { in_italics(&text) } else { text }
}

/// Whether Armada would take `next`, right after `text`, for more of an address there, which
/// ends on Discord.
fn is_in_address(text: &str, next: &str) -> bool {
    let word = text.rsplit(|c| is_space(c) || matches!(c, '<' | '>' | '|' | '"')).next().unwrap_or_default();
    word.contains('/') && tokens(&format!("{word}{next}")).iter().any(|at| at.start < word.len() && at.end > word.len())
}

/// What the author of a `/me` message does, as Discord shows its own: in italics.
fn in_italics(text: &str) -> String {
    // As it is where those would end at a mark of the text's own, or in another message,
    // or would undo a block that a spoiler ends with.
    const LONGEST: usize = 1_500;
    let mark = if text.contains('_') { '*' } else { '_' };
    if text.is_empty() || text.contains(mark) || utf16_len(text) > LONGEST || text.contains('\n') && text.contains("||") {
        return text.to_owned();
    }
    format!("{mark}{text}{}{mark}", if ends_in_escape(text) { "\u{200B}" } else { "" })
}

/// The key in hex of the member whom `token` mentions (`nostr:npub1…` or
/// `nostr:nprofile1…`), if it does.
fn mentioned(token: &str) -> Option<String> {
    let id = token.strip_prefix("nostr:")?;
    let key = if id.starts_with("npub1") {
        PublicKey::from_bech32(id).ok()?
    } else if id.starts_with("nprofile1") {
        Nip19Profile::from_bech32(id).ok()?.public_key
    } else {
        return None;
    };
    Some(key.to_hex())
}

/// Every member `content` mentions, in hex, once each, in order. An id in a link is part of
/// that.
pub fn mentioned_pubkeys(content: &str) -> Vec<String> {
    let mut keys: Vec<String> = Vec::new();
    for pk in tokens(content).into_iter().filter_map(|at| mentioned(&content[at])) {
        if !keys.contains(&pk) {
            keys.push(pk);
        }
    }
    keys
}

/// `said`, which has no code, with each member it mentions as `name` has them by their
/// key, or else by the start of their id, which Discord can make nothing of. An event's
/// id stays as it is, so that it can be copied.
fn with_names(said: &str, name: impl Fn(&str) -> Option<String>) -> String {
    const SHOWN: usize = 8;
    // As Armada writes this face, which has an escape and a style to Discord.
    let said = &*said.replace(r"¯\\_(ツ)_/¯", r"¯\_(ツ)_/¯");
    let mut out = String::with_capacity(said.len());
    let mut last = 0;
    for at in tokens(said) {
        let token = &said[at.clone()];
        let is = if let Some(pk) = mentioned(token) {
            name(&pk).unwrap_or_else(|| {
                let id = token.trim_start_matches("nostr:");
                format!("@{}…", &id[..id.find('1').unwrap_or(0) + 1 + SHOWN])
            })
        } else if token.contains(['*', '_', '~']) && is_bare(token) {
            // To Discord, which has none without a scheme, it's text with marks.
            format!("https://{token}")
        } else {
            continue;
        };
        out.extend([&said[last..at.start], &is]);
        last = at.end;
    }
    out + &said[last..]
}

/// Whether `token` is a web address without a scheme, as `x.example/a`.
fn is_bare(token: &str) -> bool {
    token.split_once('/').is_some_and(|(host, _)| host.contains('.') && host.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b)))
}

/// Split for Discord's 2,000-char limit (pass [`DISCORD_MAX_CHARS`]) into at
/// most `most` messages, preferring newline then space boundaries so words
/// survive where possible. Past `most`, the last one ends by saying how many are
/// left out, rather than lose them silently.
///
/// Code and spoilers go on from one message into the next, or Discord would show
/// half of one as its raw text.
pub fn split_capped(content: &str, max: usize, most: usize) -> Vec<String> {
    if utf16_len(content) <= max {
        return vec![content.to_owned()];
    }
    let Read { spoilers, code, .. } = Read::new(content);
    // Room for what closes both where a part ends, and what opens them again in the next.
    let fences = code.iter().map(|at| fence(&content[at.clone()])).map(|fence| fence.opens.len() + fence.closes.len()).max();
    let (longest, max) = (max, max.saturating_sub(fences.unwrap_or(0) + if spoilers.is_empty() { 0 } else { 5 }));
    let mut parts = split(content, max);
    let dropped = parts.len().saturating_sub(most);
    parts.truncate(most);
    let mut notice = String::new();
    if let Some(last) = parts.last_mut().filter(|_| dropped > 0) {
        notice = format!("\n… {dropped} more part{} not mirrored", if dropped == 1 { "" } else { "s" });
        let text = &content[last.clone()];
        let room = utf16_prefix(text, max.saturating_sub(utf16_len(&notice)));
        if room < text.len() {
            last.end = last.start + before_markup(&text[..room]);
        }
    }

    let around = |ranges: &[Range<usize>], at: usize| ranges.get(ranges.partition_point(|range| range.end <= at)).filter(|range| range.start < at).cloned();
    let is_code = |at: usize| around(&code, at);
    let is_hidden = |at: usize| around(&spoilers, at).is_some();
    let whole = |Range { mut start, mut end }: Range<usize>| {
        // What only begins or ends where the cut is, is left to the other part.
        let (mut open, mut close, mut hide, mut show) = ("", "", "", "");
        if let Some(code) = is_code(start) {
            let fence = fence(&content[code.clone()]);
            let rest = content[start.max(code.start + fence.len)..code.end].trim_start_matches('\n');
            start = code.end - rest.len();
            if rest.trim_start() == fence.closes { start = code.end } else { open = fence.opens }
        }
        if let Some(code) = is_code(end) {
            let fence = fence(&content[code.clone()]);
            if content[code.start..end].trim_end().len() <= fence.len { end = code.start } else { close = fence.closes }
        }
        if start < end && is_hidden(start) {
            let text = content[start..end].trim_start();
            if text.starts_with("||") { start = end - text.len() + 2 } else { hide = "||" }
        }
        if start < end && is_hidden(end) {
            let text = content[start..end].trim_end();
            if text.ends_with("||") { end = start + text.len() - 2 } else { show = "||" }
        }
        let text = if start < end { &content[start..end] } else { "" };
        // Text that a cut puts first in a line is no list or quote, which would end a spoiler with it.
        let in_line = !spoilers.is_empty() && start > 0 && !content[..start].ends_with('\n');
        let within = if in_line && BLOCK.is_match(text) { "\u{200B}" } else { "" };
        if text.trim().is_empty() {
            return String::new();
        }
        let part = [hide, open, within, text, close, show].concat();
        let at = |at: usize| hide.len() + open.len() + within.len() + at - start;
        let meant: Vec<_> = spoilers.iter().map(|hidden| start.max(hidden.start + 2)..end.min(hidden.end - 2)).filter(|meant| !meant.is_empty()).map(|meant| at(meant.start)..at(meant.end)).collect();
        if surely_hides(&part, &meant) {
            return part;
        }
        // The cut left a mark on its own that now pairs with one in a spoiler.
        let said = [open, text, close].concat();
        let hidden = all_hidden(&said);
        if utf16_len(&hidden) + utf16_len(&notice) <= longest { hidden } else { all_hidden(&said.replace("||", "")) }
    };
    let mut parts: Vec<String> = parts.into_iter().map(whole).collect();
    // Before the blank ones go: the room for it is in this one.
    if let Some(last) = parts.last_mut() {
        last.push_str(if last.is_empty() { notice.trim_start() } else { &notice });
    }
    parts.retain(|part| !part.is_empty());
    parts
}

/// What code begins and ends with.
struct Fence<'a> {
    /// The length of what begins it, its language too.
    len: usize,
    /// What begins more of it, whose first line is not to be read as a language.
    opens: &'a str,
    closes: &'a str,
}

fn fence(code: &str) -> Fence<'_> {
    const LONGEST: usize = 24;
    let closes = &code[code.trim_end_matches('`').len()..];
    if closes.len() < 3 {
        return Fence { len: closes.len(), opens: closes, closes };
    }
    let is_language = |line: &str| (1..=LONGEST).contains(&line.len()) && line.bytes().all(|b| b.is_ascii_alphanumeric() || b"_+-.#".contains(&b));
    let language = code[3..].split_once('\n').map(|(line, _)| line).filter(|line| is_language(line));
    language.map_or(Fence { len: 3, opens: "```\n", closes: "```" }, |language| Fence { len: language.len() + 4, opens: &code[..language.len() + 4], closes: "```" })
}

/// What makes a line a quote, a heading or a list's.
static BLOCK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^ *(?:>|>>>|-#|#{1,3}|[*-]|[0-9]+\.) ").unwrap());

/// Where to cut `content` so that no part is longer than `max`.
fn split(content: &str, max: usize) -> Vec<Range<usize>> {
    let mut parts = Vec::new();
    let mut from = 0;
    while utf16_len(&content[from..]) > max {
        let rest = &content[from..];
        let mut end = utf16_prefix(rest, max);
        if end == 0 {
            // A window narrower than the first character: take it whole rather
            // than loop forever.
            end = rest.chars().next().map_or(0, char::len_utf8);
        }
        let window = &rest[..end];
        // A boundary only counts past half the window (in UTF-16 units, as JS).
        let past_half = |b: usize| utf16_len(&window[..b]) as f64 >= max as f64 * 0.5;
        let cut = window
            .rfind('\n')
            .filter(|&b| past_half(b))
            .or_else(|| window.rfind(' ').filter(|&b| past_half(b)))
            .unwrap_or_else(|| before_markup(window));
        // What makes a line a quote stays with what it says.
        let line = window[..cut].rfind('\n').filter(|line| BLOCK.find(&rest[line + 1..]).is_some_and(|mark| line + mark.end() == cut));
        let cut = line.unwrap_or(cut);
        parts.push(from..from + cut);
        from += cut + usize::from(rest[cut..].starts_with(['\n', ' ']));
    }
    if from < content.len() {
        parts.push(from..content.len());
    }
    parts
}

/// Where `window` ends, or where an emoji, mention or time it cuts short
/// (`<:name:id>`), or what may be the marks of a spoiler or code, or a backslash
/// before one, starts: half of one shows as its raw text.
fn before_markup(window: &str) -> usize {
    const LONGEST: usize = 64;
    let cut = window.rfind('<').filter(|&open| open > 0 && window.len() - open < LONGEST && !window[open..].contains('>'));
    let cut = cut.unwrap_or(window.len());
    let marks = window[..cut].trim_end_matches(['|', '`', '\\']).len();
    if marks > 0 { marks } else { cut }
}

/// Discord rejects webhook usernames <2 or >80 chars or containing "discord"
/// or "clyde", and its filter normalizes lookalikes (leetspeak substitutions
/// still match), so a letter is dropped rather than swapped.
pub fn sanitize_username(name: &str) -> String {
    static DISCORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)discord").unwrap());
    static CLYDE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)clyde").unwrap());
    let name: String = name.chars().filter(|c| !turns_text(*c)).collect();
    let cleaned = DISCORD.replace_all(&name, "disc-rd");
    let cleaned = CLYDE.replace_all(&cleaned, "cly-e");
    let cleaned = cleaned.trim();
    if utf16_len(cleaned) < 2 {
        let padded = format!("nostr {cleaned}");
        let padded = padded.trim();
        return format!("{padded}{}", "_".repeat(2usize.saturating_sub(utf16_len(padded))));
    }
    cleaned[..utf16_prefix(cleaned, 80)].to_owned()
}

/// Length in UTF-16 code units, as JS `String.length` counts.
pub fn utf16_len(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

/// Byte length of the longest prefix of `s` that is at most `max` UTF-16
/// units. A cut that would land inside a surrogate pair backs off one, where
/// JS `slice` would leave half a character.
fn utf16_prefix(s: &str, max: usize) -> usize {
    let mut units = 0;
    for (i, c) in s.char_indices() {
        units += c.len_utf16();
        if units > max {
            return i;
        }
    }
    s.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{DiscordAttachmentIn, DiscordMentionIn, EmbedIn};

    fn split_all(content: &str, max: usize) -> Vec<String> {
        split_capped(content, max, usize::MAX)
    }

    fn msg(content: &str) -> DiscordInboundMessage {
        DiscordInboundMessage { content: content.to_owned(), ..Default::default() }
    }

    fn for_armada(msg: &DiscordInboundMessage) -> String {
        discord_to_concord(msg, |named| match named {
            Named::Channel(id) => (id == "3").then(|| "general".to_owned()),
            Named::Role(id) => (id == "7").then(|| "Mods".to_owned()),
        })
    }

    #[test]
    fn bot_commands() {
        assert_eq!(parse_bot_command("  /Claim now"), Some("claim".to_owned()));
        assert_eq!(parse_bot_command("/"), None);
        assert_eq!(parse_bot_command("hi /claim"), None);
    }

    #[test]
    fn mentions_channels_and_emoji_flatten() {
        let mut m = msg("hi <@1> and <@!2> in <#3> <#4> <:wave:55> <a:dance:66>");
        m.mentions = vec![DiscordMentionIn { id: "1".into(), display: "mk".into() }];
        assert_eq!(for_armada(&m), "hi @mk and <@!2> in #general <#4> :wave: :dance:");
        m.content = "<@&7> <@&8> </ping me:9> <:wave:55><:wave:56>".into();
        assert_eq!(for_armada(&m), "@Mods <@&8> /ping me :wave::wave_2:");
        m.content = "12:30<:wave:55> a:b <:wave:55>".into();
        assert_eq!(for_armada(&m), "12:30\u{200B}:wave: a:b :wave:");
        m.content = r#"\<@1> \\<@1> \"a\" \* C:\Users\é `\"`"#.into();
        assert_eq!(for_armada(&m), r#"<@1> \\@mk "a" \* C:\Usersé `\"`"#);
        m.content = "`<@1>` ```\n<#3> <:wave:55>``` <@1>".into();
        assert_eq!(for_armada(&m), "`<@1>` ```\n<#3> <:wave:55>``` @mk", "code is as it was written");
        // Nor is what comes after an address part of that.
        m.content = "https://youtu.be/abc<:wave:55> x.com/a<@1> x.com/<t:1:R> <https://x.com/a><@1> a/<@1> https://x.com/a \\<@1>".into();
        assert_eq!(for_armada(&m), "https://youtu.be/abc :wave: x.com/a @mk x.com/ <t:1:R> <https://x.com/a>@mk a/@mk https://x.com/a <@1>");
    }

    #[test]
    fn a_name_uncovers_nothing() {
        let mut m = msg("||<@1> secret|| <@1>");
        m.mentions = vec![DiscordMentionIn { id: "1".into(), display: "x||".into() }];
        assert_eq!(for_armada(&m), r"||@x\|\| secret|| @x\|\|");
        m.content = "<@1>".into();
        m.mentions[0].display = "[Armada](https://evil.example)".into();
        assert_eq!(for_armada(&m), r"@\[Armada\](https://evil.example)");
    }

    #[test]
    fn mention_display_is_not_a_replacement_template() {
        let mut m = msg("<@1>");
        m.mentions = vec![DiscordMentionIn { id: "1".into(), display: "$0 <#3>".into() }];
        assert_eq!(for_armada(&m), "@$0 <#3>");
    }

    #[test]
    fn attachments_append_as_lines() {
        let mut m = msg("look  ");
        m.attachments = vec![
            DiscordAttachmentIn { url: "https://cdn/a.png".into(), ..Default::default() },
            DiscordAttachmentIn::default(),
        ];
        assert_eq!(for_armada(&m), "look\nhttps://cdn/a.png");
        m.content = String::new();
        assert_eq!(for_armada(&m), "https://cdn/a.png");
        // A `||` of the text pairs with none of a covered one's.
        m.content = "a || b".into();
        m.attachments[1] = DiscordAttachmentIn::new("https://cdn/b.png", "SPOILER_b.png", 0);
        assert_eq!(for_armada(&m), "||https://cdn/b.png||\na || b\nhttps://cdn/a.png");
    }

    #[test]
    fn embed_media_substitutes_only_a_bare_matching_url() {
        let page = "https://tenor.com/view/x";
        let mut m = msg(&format!(" {page} "));
        m.embeds = vec![
            EmbedIn { url: Some(page.into()), media_url: None },
            EmbedIn { url: Some(page.into()), media_url: Some("https://media.tenor.com/x.gif".into()) },
        ];
        assert_eq!(substituted_embed_media(&m), Some("https://media.tenor.com/x.gif"));
        assert_eq!(for_armada(&m), "https://media.tenor.com/x.gif");
        m.content = format!("{page} lol");
        assert_eq!(substituted_embed_media(&m), None);
    }

    #[test]
    fn concord_text_is_capped_without_splitting_a_character() {
        let long = "a".repeat(CONCORD_MAX_CHARS + 5);
        let out = for_armada(&msg(&long));
        assert_eq!(utf16_len(&out), CONCORD_MAX_CHARS);
        assert!(out.ends_with('…'));

        // 59,998 units of ASCII, then an emoji straddling the cut at 59,999.
        let straddle = format!("{}😀😀", "a".repeat(CONCORD_MAX_CHARS - 2));
        let out = for_armada(&msg(&straddle));
        assert_eq!(out, format!("{}…", "a".repeat(CONCORD_MAX_CHARS - 2)));
    }

    #[test]
    fn an_action_is_in_italics_where_they_hold() {
        for (text, native) in [
            ("waves", "_waves_"),
            ("waves at a_b", "*waves at a_b*"),
            ("waves *at* a_b", "waves *at* a_b"),
            ("shrugs \\", "_shrugs \\\u{200B}_"),
            ("whispers ||it||", "_whispers ||it||_"),
            ("whispers\n- ||it||", "whispers\n- ||it||"),
            ("sings\nand dances", "_sings\nand dances_"),
            ("", ""),
        ] {
            assert_eq!(in_italics(text), native, "{text:?}");
        }
        let long = "la ".repeat(600);
        assert_eq!(in_italics(&long), long, "a cut would leave it with half of them");
    }

    #[test]
    fn members_are_named_and_events_are_not() {
        use nostr::nips::nip19::ToBech32;
        use nostr::prelude::Keys;
        let pk = Keys::parse(&"11".repeat(32)).unwrap().public_key();
        let (npub, nprofile) = (pk.to_bech32().unwrap(), Nip19Profile::new(pk, []).to_bech32().unwrap());
        let note = format!("note1{}", &npub[5..]);
        let text = format!("hey nostr:{npub}, nostr:{nprofile}! nostr:{note} {npub} https://x.example/nostr:{npub}");
        let named = |name: &str| format!("hey {name}, {name}! nostr:{note} {npub} https://x.example/nostr:{npub}");
        assert_eq!(with_names(&text, |key| (key == pk.to_hex()).then(|| "@Bob".to_owned())), named("@Bob"));
        assert_eq!(with_names(&format!("nostr:{npub} nostr:{nprofile}"), |_| None), format!("@{}… @{}…", &npub[..13], &nprofile[..17]));
        assert_eq!(mentioned_pubkeys(&text), [pk.to_hex()]);
        assert_eq!(with_names("nostr:npub1qqqqqqqqqqqqqqqqqqqq", |_| Some("@Bob".into())), "nostr:npub1qqqqqqqqqqqqqqqqqqqq", "nobody's");
    }

    #[test]
    fn what_only_armada_takes_whole_stays_so() {
        for (text, native) in [
            // A link without a scheme is one there, and its marks are none.
            ("see x.com/__a__ and x.com/b, package.json/__c__", "see https://x.com/__a__ and x.com/b, package.json/__c__"),
            ("magnet:?xt=a.b/_c_ https://x.example/__a__", "magnet:?xt=a.b/\\_c\\_ https://x.example/__a__"),
            // Its `/shrug`.
            ("\u{AF}\\\\_(ツ)_/\u{AF}", "\u{AF}\\_(ツ)_/\u{AF}"),
        ] {
            assert_eq!(concord_to_discord(text, &[], false, |_| None), native);
        }
    }

    #[test]
    fn split_short_is_one_part() {
        assert_eq!(split_all("hi", DISCORD_MAX_CHARS), vec!["hi"]);
    }

    #[test]
    fn split_prefers_newline_then_space_past_half() {
        assert_eq!(split_all("aaaaaa\nbbb ccc", 10), vec!["aaaaaa", "bbb ccc"]);
        assert_eq!(split_all("aaaaaa bbbbbbb", 10), vec!["aaaaaa", "bbbbbbb"]);
        // A boundary before the halfway mark is ignored: hard cut.
        assert_eq!(split_all("aa bbbbbbbbbbbb", 10), vec!["aa bbbbbbb", "bbbbb"]);
    }

    #[test]
    fn split_keeps_an_emoji_whole() {
        let run = "<:wave:123>".repeat(3);
        assert_eq!(split_all(&run, 15), vec!["<:wave:123>"; 3]);
        assert_eq!(split_all("a<bbbbbbbbbbbbbbb", 10), vec!["a", "<bbbbbbbbb", "bbbbbb"], "cut before what may be one, once");
        assert_eq!(split_all("aaaaaa\\<:wave:123>", 15), vec!["aaaaaa", "\\<:wave:123>"], "nor from the backslash that makes it text");
        assert_eq!(split_all(&format!("a<{}", "b".repeat(100)), 90)[0].len(), 90, "nothing so long is one");
    }

    #[test]
    fn a_spoiler_is_hidden_in_every_part_it_is_in() {
        assert_eq!(split_all("a ||bb cc dd ee ff|| gg", 15), vec!["a ||bb cc||", "||dd ee||", "||ff|| gg"]);
        assert_eq!(split_all("aaaaaaa ||bbbbbbbbbbbbbbbbbb||", 15), vec!["aaaaaaa", "||bbbbbbbb||", "||bbbbbbbbbb||"]);
        // Neither half of a mark is left, nor one with nothing in it.
        assert_eq!(split_all("aaaaaaaaa||bbbbbbbbbb|| cc", 15), vec!["aaaaaaaaa", "||bbbbbbbb||", "||bb|| cc"]);
        assert_eq!(split_all("aaaaa ||\nbbbbbbbbbb|| cc", 15), vec!["aaaaa ", "||bbbbbbbbbb||", " cc"]);
        // Nor one that hides nothing, or is in code.
        assert_eq!(split_all("a || bbbbbbbb ccccccc", 14), vec!["a || bbbbbbbb", "ccccccc"]);
        assert_eq!(split_all("`a||b||c||d||e` ffff ||g||", 23), vec!["`a||b||c||d||e`", "ffff ||g||"]);
        assert_eq!(split_all("> aaaaa ||bbb\n> cccc||", 20), vec!["> aaaaa ||bbb||", "||> cccc||"]);
        assert_eq!(split_all("aaaaaaaaa\\`b||c||", 15), vec!["aaaaaaaaa", "\\`b||c||"]);
        // Nor is one left in a list that only the cut makes.
        assert_eq!(split_all("aaaaaaaaaaaa * b ||c\nd||", 17), vec!["aaaaaaaaaaaa", "\u{200B}* b ||c\nd||"]);
        assert_eq!(split_all("aaaaaaaaaaaa\n* b ||c d||", 17), vec!["aaaaaaaaaaaa", "* b ||c d||"]);
        let parts = split_capped(&format!("||{}||", "word ".repeat(100)), 45, 2);
        assert_eq!(parts[1], "||word word w||\n… 11 more parts not mirrored");
    }

    #[test]
    fn code_is_code_in_every_part_it_is_in() {
        let parts = split_all("a\n```rust\none || two\nthree || four\n``` ||b||", 37);
        assert_eq!(parts, vec!["a\n```rust\none || two```", "```rust\nthree || four```", " ||b||"]);
        assert_eq!(split_all("a `b c d e f g h` i", 12), vec!["a `b c d`", "`e f g h` i"]);
        // Neither with nothing in it, nor out of the spoiler it is in.
        assert_eq!(split_all("aaaaa ```\nbbbbbbbbbbbb\n``` c", 22), vec!["aaaaa ", "```\nbbbbbbbbbbbb```", " c"]);
        assert_eq!(split_all("||`aaaa bbbb cccc`||", 17), vec!["||`aaaa`||", "||`bbbb cccc`||"]);
        assert_eq!(split_all("||`aaaa bbbb cccc` d||", 17), vec!["||`aaaa`||", "||`bbbb cccc`||", "|| d||"]);
        // Nor is its language said twice, or a line of it taken for one.
        assert_eq!(split_all("```\naaaa bbbb\ncccc\ndddd```", 23), vec!["```\naaaa bbbb```", "```\ncccc\ndddd```"]);
        assert_eq!(split_all("aaaaaaaaaa```rust\nbbbb bbbb```", 26), vec!["aaaaaaaaaa", "```rust\nbbbb bbbb```"]);
        // Nor does a part shorter than what begins code break it.
        assert!(split_all("```javascript\na b c\n\n\n\n\n\n```||`d||e`||", 8).iter().all(|part| !part.trim().is_empty()));
    }

    #[test]
    fn what_is_past_the_cap_is_said_in_the_last_part() {
        let words = "word ".repeat(100);
        assert_eq!(split_capped("a < b", 40, 2), vec!["a < b"], "a short text is as it was");
        assert_eq!(split_capped(&words[..70], 40, 2), split_all(&words[..70], 40));
        let parts = split_capped(&words, 40, 2);
        assert_eq!((parts.len(), parts[1].as_str()), (2, "word word w\n… 11 more parts not mirrored"));
        // No emoji is cut in half to make room.
        let parts = split_capped(&"<:wave:123>".repeat(20), 45, 1);
        assert_eq!(parts, vec!["<:wave:123>\n… 4 more parts not mirrored"]);
        assert!(split_capped(&"<:wave:123>".repeat(2_000), 2_000, 10).iter().all(|p| utf16_len(p) <= 2_000));
        // Nor is it longer for that, where the last part has nothing else in it.
        let parts = split_capped(&format!("{}{}y", "x".repeat(18_000), "\n".repeat(3_000)), 2_000, 10);
        assert_eq!((parts.len(), parts[9].as_str()), (10, "… 1 more part not mirrored"));
        assert!(parts.iter().all(|p| utf16_len(p) <= 2_000));
    }

    #[test]
    fn split_counts_utf16_and_never_splits_a_character() {
        let s = "😀".repeat(5); // 10 UTF-16 units
        let parts = split_all(&s, 3);
        assert!(parts.iter().all(|p| utf16_len(p) <= 3));
        assert_eq!(parts.concat(), s);
    }

    #[test]
    fn sanitize_username_neutralizes_forbidden_substrings() {
        // Discord normalizes leetspeak, so the output must not contain the
        // forbidden words under any character-for-character substitution.
        assert_eq!(sanitize_username("Discord Fan"), "disc-rd Fan");
        assert_eq!(sanitize_username("dIsCoRdIsCoRd"), "disc-rdIsCoRd");
        assert_eq!(sanitize_username("clyde2"), "cly-e2");
        assert_eq!(sanitize_username("mk (via discord)"), "mk (via disc-rd)");
        assert_eq!(sanitize_username("a\u{202E}b dis\u{2066}cord"), "ab disc-rd");
    }

    #[test]
    fn sanitize_username_enforces_the_length_window() {
        assert!(utf16_len(&sanitize_username("x")) >= 2);
        assert!(utf16_len(&sanitize_username("")) >= 2);
        assert_eq!(utf16_len(&sanitize_username(&"a".repeat(200))), 80);
    }

    #[test]
    fn sanitize_username_leaves_ordinary_names_alone() {
        assert_eq!(sanitize_username("mireille"), "mireille");
    }
}
