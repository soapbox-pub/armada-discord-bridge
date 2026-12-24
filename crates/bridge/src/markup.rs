//! Pure text helpers the router applies at the boundary: emoji in both
//! directions, Armada's shared times, markdown escaping for bridge-authored
//! chrome, and GIF-picker media resolution. Every regex here spells `\w` and
//! `\d` as ASCII classes, because that is what they mean in the JavaScript
//! these rules came from and in Discord's own validation.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::LazyLock;

use concord::emoji::{read_rumor_emoji, shortcodes};
use concord::markdown::code_ranges;
use concord::times::{read_times, time_codes};
use regex::Regex;
use url::Url;

use crate::klipy::is_klipy_media_host;
use crate::net::Prober;
use crate::types::{DiscordInboundMessage, EmbedIn};

/// Longest emoji we will hand to Discord's reaction API, in code points. Real
/// ZWJ sequences top out around ten; this leaves headroom without letting a
/// whole message through.
const MAX_REACTION_CODEPOINTS: usize = 16;

/// Longest display name we will place in an embed. Discord's description cap is
/// 4096; a name is not what should be allowed to approach it.
const MAX_EMBED_NAME_CHARS: usize = 80;

/// Discord's own rule for a custom-emoji name. Both directions validate against
/// it, because on the way back to Discord the shortcode goes into an API PATH:
/// a kind 7 whose emoji tag named itself with 60KB of text put all 60KB into
/// `PUT /channels/…/reactions/{emoji}/@me`.
static EMOJI_NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_]{2,32}$").unwrap());

/// One of Discord's custom emoji: its id, and whether it's animated.
pub type NativeEmoji = (String, bool);

/// NIP-25 reaction content -> a Discord-reactable unicode emoji, or `None` for
/// content Discord would reject ("+"/"" mean like, "-" dislike; a NIP-30
/// `:shortcode:` is [`native_reaction`]'s).
///
/// The test used to be "contains a pictograph" while the RETURN was the entire
/// trimmed content, so a kind 7 whose content was "👍" followed by 60KB of text
/// put all 60KB into an API path. Containing an emoji is not being one: the
/// whole string now has to be emoji scaffolding — pictographs, components (skin
/// tones, regional indicators), ZWJ and variation selectors — and short.
pub fn reaction_emoji(content: &str) -> Option<String> {
    static SHORTCODE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^:.+:$").unwrap());
    static PICTOGRAPH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\p{Extended_Pictographic}").unwrap());
    static ONLY_EMOJI: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(?:\p{Extended_Pictographic}|\p{Emoji_Component}|\x{200D}|\x{FE0F})+$").unwrap());
    let c = content.trim();
    if c.is_empty() || c == "+" {
        return Some("👍".into());
    }
    if c == "-" {
        return Some("👎".into());
    }
    if SHORTCODE.is_match(c) {
        return None;
    }
    // A pictograph must be PRESENT — Emoji_Component alone admits bare digits,
    // which are keycap parts — and must be all there IS.
    if !PICTOGRAPH.is_match(c) || c.chars().count() > MAX_REACTION_CODEPOINTS || !ONLY_EMOJI.is_match(c) {
        return None;
    }
    Some(c.to_owned())
}

/// Neutralise Discord markdown in text somebody else wrote, for where bridged
/// text lands in bridge-authored chrome rather than as a message's own text: a
/// reply's line naming what it answers, and a mentioned member's name.
///
/// Backslash-escaping is what Discord itself honours. `[`/`]`/`(`/`)` are the
/// pair that matters (link syntax); the emphasis and spoiler marks are included
/// so a name cannot restyle the sentence around it, `<` so it cannot form a
/// mention, and `\` first so the escapes we add are not themselves escaped away.
pub fn escape_markdown(text: &str) -> String {
    let mut clipped = String::new();
    let mut units = 0;
    let mut cut = false;
    for ch in text.chars() {
        units += ch.len_utf16();
        if units > MAX_EMBED_NAME_CHARS {
            cut = true;
            break;
        }
        clipped.push(ch);
    }
    if cut {
        clipped.push('…');
    }
    let mut out = String::with_capacity(clipped.len());
    for ch in clipped.chars() {
        if "\\`*_~|[]()<>#-".contains(ch) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Stable, public CDN URL for a Discord custom emoji.
pub fn discord_emoji_url(id: &str, animated: bool) -> String {
    format!("https://cdn.discordapp.com/emojis/{id}.{}", if animated { "gif" } else { "png" })
}

/// The emoji id in a Discord CDN URL, or `None` if the URL is not one.
///
/// Parsed rather than substring-matched: the old test looked for
/// `cdn.discordapp.com/emojis/<digits>.` ANYWHERE in the string, so
/// `https://evil.example/?x=cdn.discordapp.com/emojis/1.` passed and a foreign
/// host got to name the emoji Discord would be asked about.
fn discord_emoji(raw: &str) -> Option<NativeEmoji> {
    static PATH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/emojis/([0-9]{1,25})\.([A-Za-z0-9_]+)$").unwrap());
    let url = Url::parse(raw).ok()?;
    if url.scheme() != "https" || url.host_str() != Some("cdn.discordapp.com") {
        return None;
    }
    let m = PATH.captures(url.path())?;
    Some((m[1].to_owned(), &m[2] == "gif"))
}

/// Custom emoji in raw Discord content (`<:name:id>` / `<a:name:id>`) -> NIP-30
/// `["emoji", shortcode, url]` tags, one per distinct shortcode. The transform
/// flattens the markup to `:name:`; these let Armada render the image.
pub fn custom_emoji_tags(content: &str) -> Vec<Vec<String>> {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<(a?):([A-Za-z0-9_]+):([0-9]+)>").unwrap());
    let mut tags = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for m in RE.captures_iter(content) {
        if !seen.insert(m[2].to_owned()) {
            continue;
        }
        tags.push(vec!["emoji".into(), m[2].to_owned(), discord_emoji_url(&m[3], &m[1] == "a")]);
    }
    tags
}

/// Discord's own emoji for each custom emoji a rumor carries, by shortcode: the
/// one its image on Discord's CDN is of, else the server's of the same name,
/// since a webhook can't bring an image of its own. One with neither stays
/// text, and so does a shortcode the tags don't draw in Armada.
fn native_emoji(tags: &[Vec<String>], server: impl Fn(&str) -> Option<NativeEmoji>) -> HashMap<String, NativeEmoji> {
    let emoji = read_rumor_emoji(tags);
    let plain = emoji.plain.into_iter().map(|(code, url)| (code, discord_emoji(&url)));
    let sealed = emoji.sealed.into_iter().map(|e| (e.shortcode, None));
    plain
        .chain(sealed)
        .filter(|(code, _)| EMOJI_NAME.is_match(code))
        .filter_map(|(code, own)| own.or_else(|| server(&code)).map(|native| (code, native)))
        .collect()
}

/// An Armada message's text with its shared times and custom emoji as Discord's
/// own. Only where Armada draws them: code, links and mentions stay as written.
pub fn draw_natively(content: &str, tags: &[Vec<String>], server: impl Fn(&str) -> Option<NativeEmoji>) -> String {
    static AS_WRITTEN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)(?:(?:https?|wss?)://|(?:[a-z0-9_-]{1,63}\.){1,10}[a-z]{2,24}/)[^\s<>|"]+|nostr:[a-z0-9]+"#).unwrap()
    });
    let emoji = native_emoji(tags, server);
    let times = read_times(tags, content);
    if emoji.is_empty() && times.is_empty() {
        return content.to_owned();
    }
    // What isn't plain text, and what a time becomes. Of two that overlap the
    // first stands: a time in a link or in code is part of it.
    let mut pieces: Vec<(Range<usize>, Option<String>)> = code_ranges(content).into_iter().map(|at| (at, None)).collect();
    pieces.extend(AS_WRITTEN.find_iter(content).map(|m| (m.range(), None)));
    // The `:123:` of a code someone typed would read as a shortcode.
    pieces.extend(time_codes(content).into_iter().map(|t| (t.at, None)));
    pieces.extend(times.into_iter().map(|t| (t.at.clone(), Some(t.code()))));
    pieces.sort_by_key(|(at, _)| at.start);

    let mut out = String::with_capacity(content.len());
    let mut last = 0;
    for (at, drawn) in pieces {
        if at.start < last {
            continue;
        }
        push_with_emoji(&mut out, &content[last..at.start], &emoji);
        out.push_str(drawn.as_deref().unwrap_or(&content[at.clone()]));
        last = at.end;
    }
    push_with_emoji(&mut out, &content[last..], &emoji);
    out
}

fn push_with_emoji(out: &mut String, text: &str, emoji: &HashMap<String, NativeEmoji>) {
    let mut last = 0;
    for (at, code) in shortcodes(text) {
        let Some((id, animated)) = emoji.get(code) else { continue };
        out.push_str(&text[last..at.start]);
        out.push_str(&format!("<{}:{code}:{id}>", if *animated { "a" } else { "" }));
        last = at.end;
    }
    out.push_str(&text[last..]);
}

/// An Armada reaction with a custom emoji, as the reaction API names Discord's
/// own (`name:id`). The tag naming the reaction's shortcode is its image, as in
/// Armada; any other says nothing about it.
pub fn native_reaction(content: &str, tags: &[Vec<String>], server: impl Fn(&str) -> Option<NativeEmoji>) -> Option<String> {
    let code = content.strip_prefix(':')?.strip_suffix(':')?;
    native_emoji(tags, server).get(code).map(|(id, _)| format!("{code}:{id}"))
}

/// URLs that ride as file uploads leave the content, or Discord renders the
/// media twice (link unfurl + attachment). Oversized or failed blobs never make
/// this list, so their links survive.
pub fn strip_attached_urls(content: &str, urls: &[String]) -> String {
    static TRAILING: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^\S\n]+\n").unwrap());
    static BLANKS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\n{3,}").unwrap());
    if urls.is_empty() {
        return content.to_owned();
    }
    let mut text = content.to_owned();
    for url in urls {
        text = text.replace(url.as_str(), "");
    }
    let text = TRAILING.replace_all(&text, "\n");
    BLANKS.replace_all(&text, "\n\n").trim().to_owned()
}

/// GIF pickers (Tenor, Klipy) expose only an mp4 in the Discord embed; the
/// provider almost always hosts a true .gif too. Probe the likely URLs
/// (extension swap, Tenor's page-url + .gif redirect) and keep the mp4 only when
/// no candidate actually serves an image.
pub async fn resolve_gif_variant(page_url: &str, media_url: &str, prober: &dyn Prober) -> String {
    static GIF: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\.gif(\?|$)").unwrap());
    static MP4: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\.mp4(\?|$)").unwrap());
    static SLASHES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"/+$").unwrap());
    if GIF.is_match(media_url) {
        return media_url.to_owned();
    }
    // Klipy answers every missing rendition with one placeholder image — 200,
    // `image/gif` — so the swap below "verifies" for every Klipy send and the
    // placeholder crosses instead of the GIF. Only the Items API (klipy.rs)
    // knows the real .gif; without it the mp4 goes to the transcode fallback.
    if is_klipy_media_host(media_url) || is_klipy_media_host(page_url) {
        return media_url.to_owned();
    }
    let candidates = [MP4.replace(media_url, ".gif$1").into_owned(), format!("{}.gif", SLASHES.replace(page_url, ""))];
    for url in candidates.iter().filter(|u| u.as_str() != media_url) {
        // Guarded, not a bare fetch: `media_url` is an OpenGraph value read off
        // whatever page the message linked, so its author picks the host.
        if let Some(res) = prober.probe(url).await
            && res.ok
            && res.mime.starts_with("image/")
        {
            return url.clone();
        }
    }
    media_url.to_owned()
}

/// When the message is only a GIF-picker page link, upgrade its embed media to
/// a true .gif.
pub async fn upgrade_gif_embed(msg: DiscordInboundMessage, prober: &dyn Prober) -> DiscordInboundMessage {
    static BARE_URL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^https?://\S+$").unwrap());
    let bare = msg.content.trim().to_owned();
    if !BARE_URL.is_match(&bare) {
        return msg;
    }
    let Some(media) = msg.embeds.iter().find(|e| e.url.as_deref() == Some(bare.as_str())).and_then(|e| e.media_url.clone()) else {
        return msg;
    };
    let media_url = resolve_gif_variant(&bare, &media, prober).await;
    DiscordInboundMessage { embeds: vec![EmbedIn { url: Some(bare), media_url: Some(media_url) }], ..msg }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reaction_emoji_passes_real_emoji_and_refuses_payloads() {
        for e in ["👍", "🔥", "👨‍👩‍👧‍👦", "👍🏽", "❤️"] {
            assert_eq!(reaction_emoji(e).as_deref(), Some(e), "{e}");
        }
        assert_eq!(reaction_emoji("+").as_deref(), Some("👍"));
        assert_eq!(reaction_emoji("").as_deref(), Some("👍"));
        assert_eq!(reaction_emoji("-").as_deref(), Some("👎"));
        assert_eq!(reaction_emoji(&format!("👍{}", "x".repeat(60_000))), None);
        assert_eq!(reaction_emoji("👍 nice"), None);
        assert_eq!(reaction_emoji(&"👍".repeat(17)), None);
        assert_eq!(reaction_emoji(":blob:"), None);
        assert_eq!(reaction_emoji("hello"), None);
        assert_eq!(reaction_emoji("123"), None);
        // Flags are regional indicators, not pictographs; the TS refuses them too.
        assert_eq!(reaction_emoji("🇺🇸"), None);
    }

    #[test]
    fn escape_markdown_defuses_links_and_clips() {
        assert_eq!(escape_markdown("[#general](https://phishing.example)"), r"\[\#general\]\(https://phishing.example\)");
        assert_eq!(escape_markdown("alice"), "alice");
        let long = escape_markdown(&"a".repeat(200));
        assert_eq!(long, format!("{}…", "a".repeat(80)));
    }

    #[test]
    fn custom_emoji_round_trip() {
        let tags = custom_emoji_tags("hi <:blob:123> <a:dance:456> <:blob:123>");
        assert_eq!(
            tags,
            vec![
                vec!["emoji".to_string(), "blob".into(), "https://cdn.discordapp.com/emojis/123.png".into()],
                vec!["emoji".to_string(), "dance".into(), "https://cdn.discordapp.com/emojis/456.gif".into()],
            ]
        );
        assert_eq!(draw_natively("hi :blob: :dance:", &tags, no_server), "hi <:blob:123> <a:dance:456>");
        assert_eq!(native_reaction(":dance:", &tags, no_server).as_deref(), Some("dance:456"), "the tag naming it, not the first");
        assert_eq!(native_reaction(":other:", &tags, no_server), None);
    }

    fn no_server(_: &str) -> Option<NativeEmoji> {
        None
    }

    fn tag(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|p| (*p).to_owned()).collect()
    }

    #[test]
    fn refuses_emoji_urls_that_only_mention_the_cdn() {
        let tags = vec![tag(&["emoji", "blob", "https://evil.example/?x=cdn.discordapp.com/emojis/1.png"])];
        assert_eq!(draw_natively(":blob:", &tags, no_server), ":blob:");
        assert_eq!(native_reaction(":blob:", &tags, no_server), None);
        let long = "x".repeat(60);
        let tags = vec![tag(&["emoji", &long, "https://cdn.discordapp.com/emojis/1.png"])];
        assert_eq!(native_reaction(&format!(":{long}:"), &tags, no_server), None);
    }

    #[test]
    fn an_emoji_discord_has_no_image_of_is_the_servers_of_that_name() {
        let server = |name: &str| (name == "party").then(|| ("77".to_owned(), true));
        let (key, nonce, ox) = ("a".repeat(64), "b".repeat(32), "c".repeat(64));
        let imeta = |url: &str, key: &str| {
            vec!["imeta".into(), format!("url {url}"), "m image/png".into(), "encryption-algorithm aes-gcm".into(), format!("decryption-key {key}"), format!("decryption-nonce {nonce}"), format!("ox {ox}")]
        };
        let sealed = vec![tag(&["emoji", "party", "https://b.example/1"]), imeta("https://b.example/1", &key), tag(&["emoji", "gone", "https://b.example/2"])];
        assert_eq!(draw_natively(":party: :gone: :party", &sealed, server), "<a:party:77> :gone: :party");
        assert_eq!(native_reaction(":party:", &sealed, server).as_deref(), Some("party:77"));
        // Its own image wins over a namesake, and what Armada leaves as text stays text.
        let own = vec![tag(&["emoji", "party", "https://cdn.discordapp.com/emojis/5.png"])];
        assert_eq!(draw_natively(":party:", &own, server), "<:party:5>");
        assert_eq!(draw_natively(":party:", &[], server), ":party:");
        let unreadable = vec![tag(&["emoji", "party", "https://b.example/1"]), imeta("https://b.example/1", "short")];
        assert_eq!(draw_natively(":party:", &unreadable, server), ":party:");
    }

    #[test]
    fn times_and_emoji_are_drawn_only_where_armada_draws_them() {
        let at = |from: usize, unix: &str, len: usize| vec!["time".to_owned(), from.to_string(), (from + len).to_string(), unix.to_owned(), "R".into()];
        let emoji = tag(&["emoji", "20", "https://cdn.discordapp.com/emojis/9.png"]);
        let time = "2021-04-20 21:20:30 UTC";
        let draw = |text: &str, from: usize| draw_natively(text, &[emoji.clone(), at(from, "1618953630", 23)], no_server);
        assert_eq!(draw(&format!("é {time}:20:"), 2), "é <t:1618953630:R><:20:9>", "a time's own `:20:` is no emoji");
        assert_eq!(draw(&format!("`{time} :20:` :20:"), 1), format!("`{time} :20:` <:20:9>"));
        let linked = format!("https://x.example/{time}");
        assert_eq!(draw_natively(&linked, &[at(18, "1618953630", 23)], no_server), linked);
        for as_written in ["https://x.example/:20:/a", "x.example/:20:", "<t:20:R>", "```\n:20:\n```"] {
            assert_eq!(draw(&format!("{as_written} :20:"), 0), format!("{as_written} <:20:9>"));
        }
        assert_eq!(draw("nostr:npub1qqq:20:", 0), "nostr:npub1qqq<:20:9>");
        // A tag over other text, or naming another moment, says nothing.
        for tags in [vec![], vec![at(1, "1618953630", 23)], vec![at(0, "1618953631", 23)]] {
            assert_eq!(draw_natively(time, &tags, no_server), time);
        }
    }

    #[test]
    fn strips_attached_urls() {
        let urls = vec!["https://b.example/x.png".to_string()];
        assert_eq!(strip_attached_urls("look \nhttps://b.example/x.png\n\n\nend", &urls), "look\n\nend");
        assert_eq!(strip_attached_urls("https://b.example/x.png", &urls), "");
    }
}
