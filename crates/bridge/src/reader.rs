//! What a message hides and which of it is code, as Discord reads it: a port of the
//! rules its client is known to have (`simple-markdown`'s, and its own). Wherever the
//! text has been read to, the first rule that fits takes all it can, so a spoiler ends
//! at the next `||` whatever that is in, and one begun in a style ends with it.

use std::cell::LazyCell;
use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::sync::LazyLock;

use concord::markdown::{SPACE, is_space, within};
use regex::Regex;

/// What Discord reads in a message, marks and all, in order.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Read {
    pub spoilers: Vec<Range<usize>>,
    /// Its code, that in a spoiler too.
    pub code: Vec<Range<usize>>,
    /// Each character that isn't shown, as a style's mark or a backslash before one. Of
    /// code's, those around more than a line of it, which is code to Discord alone.
    pub marks: Vec<usize>,
}

/// How a `[name](address)` is read.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Links {
    /// As a link if it is one to the web, and else as any other text.
    Web,
    /// As a link whatever its address is, with its name read.
    Any,
    /// The same, but all of it as it is typed.
    Raw,
}

/// How Discord reads, of which this much isn't known: whether blocks are `nested` in lists
/// and in styles, with tabs as spaces, or each list's item is on its own and no block is in
/// a style.
#[derive(Clone, Copy)]
struct Way {
    nested: bool,
    links: Links,
}

impl Way {
    /// Each that would read `text` differently.
    fn all(text: &str) -> impl Iterator<Item = Way> {
        let links: &[Links] = if text.contains("](") { &[Links::Web, Links::Any, Links::Raw] } else { &[Links::Web] };
        links.iter().flat_map(|links| [true, false].map(|nested| Way { nested, links: *links }))
    }
}

impl Read {
    /// With all that Discord may hide.
    pub fn new(text: &str) -> Self {
        let mut all = Read::default();
        for Read { spoilers, code, marks } in Way::all(text).map(|way| Self::by(text, way)) {
            if all.code.is_empty() {
                all.code = code;
            }
            all.marks.extend(marks);
            if all.spoilers != spoilers {
                all.spoilers.extend(spoilers);
                all.spoilers.sort_by_key(|at| at.start);
                all.spoilers.dedup_by(|next, last| {
                    let one = next.start < last.end;
                    last.end = if one { last.end.max(next.end) } else { last.end };
                    one
                });
            }
        }
        all.marks.sort_unstable();
        all.marks.dedup();
        all
    }

    fn by(text: &str, way: Way) -> Self {
        let mut read = Read::default();
        let text = if way.nested { &*text.replace('\t', " ") } else { text };
        Reader::new(text, way, &|at| at).read(0..text.len(), Within::default(), &mut read);
        read
    }
}

/// Whether Discord surely hides all that `text` says in `meant`.
pub fn surely_hides(text: &str, meant: &[Range<usize>]) -> bool {
    Way::all(text).all(|way| hides(&Read::by(text, way).spoilers, text, meant))
}

/// Whether all that `text` says in `meant` is in one of the `hidden` ranges, which are in order.
pub fn hides(hidden: &[Range<usize>], text: &str, meant: &[Range<usize>]) -> bool {
    let unseen = |at: usize, c: char| is_space(c) || c == '\u{200B}' || within(hidden, at);
    meant.iter().all(|part| text[part.clone()].char_indices().all(|(at, c)| unseen(part.start + at, c)))
}

/// Styles, lists and links in others past this are text, which bounds the recursion.
const MAX_DEPTH: usize = 24;

/// What the text being read is in.
#[derive(Clone, Copy)]
struct Within {
    quote: bool,
    /// Whether a block may begin where a line does, and whether the text begins one.
    blocks: bool,
    begins: bool,
    /// How many spaces its lines may start with that are the lists' it is in.
    indent: usize,
    depth: usize,
}

impl Default for Within {
    fn default() -> Self {
        Self { quote: false, blocks: true, begins: true, indent: 0, depth: 0 }
    }
}

struct Reader<'a> {
    text: &'a str,
    way: Way,
    /// Where in the message a place in the text is, which a quote has without its marks.
    place: &'a dyn Fn(usize) -> usize,
    /// Each run of backticks, and where they start by how many they are.
    runs: Vec<Range<usize>>,
    ticks: BTreeMap<usize, Vec<usize>>,
}

impl<'a> Reader<'a> {
    fn new(text: &'a str, way: Way, place: &'a dyn Fn(usize) -> usize) -> Self {
        let (mut runs, mut ticks) = (Vec::new(), BTreeMap::<usize, Vec<usize>>::new());
        let mut at = 0;
        while let Some(start) = text[at..].find('`').map(|found| at + found) {
            at = start + run(&text[start..], '`');
            runs.push(start..at);
            ticks.entry(at - start).or_default().push(start);
        }
        Self { text, way, place, runs, ticks }
    }

    /// Reads `part` of the text on its own.
    fn read(&self, part: Range<usize>, is: Within, out: &mut Read) {
        // The marks known to have no other after them, as which a run of them would
        // each look for one through all that is left.
        let mut alone: Vec<&str> = Vec::new();
        let named = LazyCell::new(|| named_links(&self.text[part.clone()]));
        // Where the last `:` that was looked for is, and the last place for a `>`.
        let (mut colon, mut close) = (part.start, part.start);
        let mut at = part.start;
        while let Some(c) = self.text[at..part.end].chars().next() {
            let begins = if at == part.start { is.begins } else { self.text[..at].ends_with('\n') };
            // What a style, a spoiler or a link's name has.
            let inner = Within { blocks: is.blocks && self.way.nested, begins, depth: is.depth + 1, ..is };
            if begins && is.blocks && is.depth < MAX_DEPTH {
                let end = self.block(at..part.end, is, out);
                if end > at {
                    at = end;
                    continue;
                }
            }
            let rest = &self.text[at..part.end];
            let after = |len: usize| rest[len..].chars().next().map_or(len, |c| len + c.len_utf8());
            at += match c {
                '\\' => match rest[1..].chars().next().filter(|c| !c.is_ascii_alphanumeric() && !is_space(*c)) {
                    Some(c) => {
                        out.marks.push((self.place)(at));
                        1 + c.len_utf8()
                    }
                    None => 1,
                },
                '`' => match self.code(at..part.end) {
                    Some((mark, end)) => {
                        out.code.push((self.place)(at)..(self.place)(end));
                        if mark < 3 && self.text[at..end].contains('\n') {
                            out.marks.extend((at..at + mark).chain(end - mark..end).map(self.place));
                        }
                        end - at
                    }
                    None => 1,
                },
                '|' if rest.starts_with("||") && !alone.contains(&"||") => match rest[after(2)..].find("||") {
                    Some(close) => {
                        let end = at + after(2) + close;
                        out.spoilers.push((self.place)(at)..(self.place)(end + 2));
                        // It holds no spoiler, but may hold code.
                        self.read(at + 2..end, inner, out);
                        end + 2 - at
                    }
                    None => {
                        alone.push("||");
                        1
                    }
                },
                '*' | '_' | '~' if is.depth < MAX_DEPTH => match style(rest, &mut alone) {
                    Some((mark, len)) => {
                        out.marks.extend((0..mark).chain(len - mark..len).map(|mark| (self.place)(at + mark)));
                        self.read(at + mark..at + len - mark, inner, out);
                        len
                    }
                    None => 1,
                },
                '[' if self.way.links != Links::Web => match named.get(&(at - part.start)) {
                    Some((name, end)) => {
                        if self.way.links == Links::Any && is.depth < MAX_DEPTH {
                            self.read(at + 1..part.start + name, inner, out);
                        }
                        part.start + end - at
                    }
                    None => 1,
                },
                '<' | '[' | 'h' | 's' => match link(rest) {
                    Some((name, len)) => {
                        self.read(at + name.start..at + name.end, inner, out);
                        len
                    }
                    // Any other address in `<` and `>` may be a link too.
                    None if c == '<' && self.way.nested => {
                        let next = |known: usize, marks: &[char]| if known > at { known } else { self.text[at + 1..part.end].find(marks).map_or(part.end, |next| at + 1 + next) };
                        (colon, close) = (next(colon, &[':']), next(close, &[' ', '>']));
                        let is_one = at + 1 < colon && colon + 2 < close && self.text[colon + 1..].starts_with('/') && self.text[close..part.end].starts_with('>');
                        if is_one { close + 1 - at } else { 1 }
                    }
                    None => 1,
                },
                '¯' if rest.starts_with(SHRUG) => SHRUG.len(),
                c => c.len_utf8(),
            };
        }
    }

    /// Reads the block that begins `part`, and returns where it ends: where it begins if
    /// there is none.
    fn block(&self, part: Range<usize>, is: Within, out: &mut Read) -> usize {
        static ALL_QUOTED: LazyLock<Regex> = LazyLock::new(|| Regex::new("^ *>>> ").expect("a valid pattern"));
        static QUOTED: LazyLock<Regex> = LazyLock::new(|| Regex::new("^ *> ").expect("a valid pattern"));
        static TITLE: LazyLock<Regex> = LazyLock::new(|| Regex::new("^ *(?:#{1,3}|-#) +").expect("a valid pattern"));
        static ITEM: LazyLock<Regex> = LazyLock::new(|| Regex::new("^ *(?:[*-]|[0-9]+[.]) +").expect("a valid pattern"));
        let rest = &self.text[part.clone()];
        let first = rest.split_inclusive('\n').next().unwrap_or_default();
        let mut inner = Within { begins: true, depth: is.depth + 1, ..is };
        if !is.quote && let Some(mark) = ALL_QUOTED.find(first) {
            let from = part.start + mark.end();
            Reader::new(&self.text[from..part.end], self.way, &|at| (self.place)(from + at)).read(0..part.end - from, Within { quote: true, ..inner }, out);
            return part.end;
        }
        if !is.quote && QUOTED.is_match(first) {
            // As one text without its marks, and where each line of that is.
            let (mut said, mut lines, mut end) = (String::new(), Vec::new(), part.start);
            for line in rest.split_inclusive('\n') {
                let Some(mark) = QUOTED.find(line) else { break };
                lines.push((said.len(), end + mark.end()));
                said.push_str(&line[mark.end()..]);
                end += line.len();
            }
            let place = |at: usize| {
                let (from, line) = lines[lines.partition_point(|(from, _)| *from <= at).max(1) - 1];
                (self.place)(line + at - from)
            };
            Reader::new(&said, self.way, &place).read(0..said.len(), Within { quote: true, ..inner }, out);
            return end;
        }
        let (mark, end) = if let Some(mark) = TITLE.find(first).filter(|mark| mark.end() < first.trim_end_matches('\n').len()) {
            (mark.end(), part.start + first.len())
        } else if let Some(mark) = ITEM.find(first) {
            // With the lines after it that are further in, but for items beside it, and with
            // the next one in any case if it says nothing itself.
            let further = |line: &str| run(line, ' ').saturating_sub(is.indent);
            let is_beside = |line: &str| ITEM.is_match(line) && (!self.way.nested || further(line) == further(first));
            let mut is_bare = self.way.nested && &first[mark.end()..] == "\n";
            let more = rest[first.len()..].split_inclusive('\n').take_while(|line| (std::mem::take(&mut is_bare) || further(line) > 0) && !is_beside(line));
            if self.way.nested {
                inner.indent += mark.end() - (run(first, ' ') - further(first));
            }
            (mark.end(), part.start + first.len() + more.map(str::len).sum::<usize>())
        } else {
            return part.start;
        };
        self.read(part.start + mark..end, Within { blocks: self.way.nested, ..inner }, out);
        end
    }

    /// How many backticks are on either side of the code that `part` begins with, and where
    /// it ends, if it does.
    fn code(&self, part: Range<usize>) -> Option<(usize, usize)> {
        static LANGUAGE: LazyLock<Regex> = LazyLock::new(|| Regex::new("^[A-Za-z0-9_+.#-]+\n").expect("a valid pattern"));
        let rest = &self.text[part.clone()];
        let ticks = self.runs[self.runs.partition_point(|run| run.end <= part.start)].end.min(part.end) - part.start;
        if let Some(block) = rest.strip_prefix("```") {
            // What it says starts with no line's end, but may with another backtick.
            let close = |from: usize| {
                let from = block.len() - block[from..].trim_start_matches('\n').len();
                let first = block[from..].chars().next()?;
                Some(from + first.len_utf8() + block[from + first.len_utf8()..].find("```")?)
            };
            if let Some(close) = LANGUAGE.find(block).and_then(|language| close(language.end())).or_else(|| close(0)) {
                return Some((3, part.start + 3 + close + 3));
            }
        }
        // It ends at a run of as many backticks as it begins with, which may be fewer than are there.
        self.ticks.range(..=ticks).rev().find_map(|(len, runs)| {
            let close = runs.get(runs.partition_point(|run| *run < part.start + ticks))?;
            (close + len <= part.end).then_some((*len, close + len))
        })
    }
}

/// Where `text` has a `[name](address)` of any address: where the name and where all of it
/// ends, by where it begins. In a name each `[` goes to the next `]`, and a `]` is part of it
/// if another is before the next `[`. Of two that begin at one place, the longer.
fn named_links(text: &str) -> HashMap<usize, (usize, usize)> {
    let addresses = addresses(text);
    // For each bracket whether it closes, and the ends of a link whose name goes on to it.
    // The last comes first.
    let mut brackets: Vec<(bool, Option<(usize, usize)>)> = Vec::new();
    // The last of them that closes.
    let mut close = None;
    let mut links = HashMap::new();
    for (at, c) in text.char_indices().rev().filter(|(_, c)| matches!(c, '[' | ']')) {
        let next = brackets.last().copied();
        if c == '[' {
            links.extend(next.and_then(|(_, ends)| Some((at, ends?))));
            // In another's name, it goes to the next that closes, and that to what is after.
            let after = close.and_then(|close: usize| brackets[..close].last()).and_then(|(_, ends)| *ends);
            brackets.push((false, after));
        } else {
            let own = || {
                let from = text[at..].starts_with("](").then_some(at + 2)?;
                let address = text.len() - text[from..].trim_start_matches(is_space).len();
                [address, from].into_iter().map(|at| addresses[at] as usize).find(|end| *end > 0).map(|end| (at, end))
            };
            close = Some(brackets.len());
            brackets.push((true, next.filter(|(closes, _)| *closes).and_then(|(_, ends)| ends).or_else(own)));
        }
    }
    links
}

/// For each place in `text`, where a link ends whose address begins there, or 0 if none
/// does. The address may be any, but with white space only in brackets of its own, and may
/// have a title after it.
fn addresses(text: &str) -> Vec<u32> {
    let mut ends = vec![0; text.len() + 1];
    // Of what is after a place: the first that is no white space, and the first `)`.
    let (mut next, mut paren) = ((text.len(), ' '), text.len());
    // Where a link ends whose title ends at the next quote that may end one, and at the one
    // after `next`, if that is a quote.
    let (mut title, mut titled) = (0, 0);
    for (at, c) in text.char_indices().rev() {
        let after = at + c.len_utf8();
        if !is_space(c) {
            let is_quote = matches!(c, '\'' | '"');
            titled = if is_quote { title } else { 0 };
            if is_quote && next.1 == ')' {
                title = next.0 as u32 + 1;
            }
            next = (at, c);
        }
        ends[at] = match c {
            _ if next.1 == ')' => next.0 as u32 + 1,
            c if is_space(c) => titled,
            '(' if paren < text.len() && ends[paren + 1] > 0 => ends[paren + 1],
            '\\' => text[after..].chars().next().filter(|c| *c != '\n').map_or(0, |c| ends[after + c.len_utf8()]),
            _ => ends[after],
        };
        if c == ')' {
            paren = at;
        }
    }
    ends
}

/// The one emoticon whose marks are none.
const SHRUG: &str = r"¯\_(ツ)_/¯";

/// How many `c` a text starts with.
fn run(text: &str, c: char) -> usize {
    text.chars().take_while(|next| *next == c).count()
}

/// The style that `text` starts with: the length of its marks, and of all of it. Of two
/// that fit, the longer. `alone` are the marks known to have no other left.
fn style(text: &str, alone: &mut Vec<&'static str>) -> Option<(usize, usize)> {
    let twice = ["**", "__", "~~"].into_iter().find(|mark| text.starts_with(mark)).filter(|mark| !alone.contains(mark));
    let twice = twice.and_then(|mark| {
        let len = paired(text, mark);
        if len.is_none() {
            alone.push(mark);
        }
        Some((2, len?))
    });
    let once = if text.starts_with('~') { None } else { single(text).map(|len| (1, len)) };
    [twice, once].into_iter().flatten().max_by_key(|(_, len)| *len)
}

/// The length of what is between two `mark`s of two, with them.
fn paired(text: &str, mark: &str) -> Option<usize> {
    let (escapes, not_after) = if mark == "~~" { (false, '_') } else { (true, mark.chars().next()?) };
    let mut at = 2;
    while let Some(c) = text[at..].chars().next() {
        if at > 2 && text[at..].starts_with(mark) && !text[at + 2..].starts_with(not_after) {
            return Some(at + 2);
        }
        at += c.len_utf8();
        if c == '\\' && escapes {
            at += text[at..].chars().next().map_or(0, char::len_utf8);
        }
    }
    None
}

/// The length of what is between two single `*` or `_`, with them.
fn single(text: &str) -> Option<usize> {
    let mark = text.chars().next()?;
    let is_word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let mut before = text[1..].chars().next().filter(|c| mark == '_' || !is_space(*c))?;
    let mut at = 1;
    while let Some(c) = text[at..].chars().next() {
        let next = text[at + c.len_utf8()..].chars().next();
        if c == mark && next == Some(mark) {
            at += 1;
        } else if c == mark {
            let ends = if mark == '*' { !is_space(before) } else { !next.is_some_and(is_word) };
            return (at > 1 && ends).then_some(at + 1);
        } else if c == '\\' {
            at += next.map_or(0, char::len_utf8);
        }
        at += c.len_utf8();
        before = c;
    }
    None
}

/// The link that `text` starts with, or what Discord has in `<` and `>`, whose marks are
/// none: where its name is, if it has one, and its length.
fn link(text: &str) -> Option<(Range<usize>, usize)> {
    static LINK: LazyLock<Regex> = LazyLock::new(|| {
        let address = format!(r"<(?:https?://[^{SPACE}<>]+|(?:a?:[A-Za-z0-9_]{{2,32}}|/[^<>:\n]{{1,100}}):[0-9]{{17,21}})>|(?:https?|steam)://[^{SPACE}<]+[^<.,:;\x22'\]{SPACE}]");
        let named = format!(r"\[(?P<name>(?:\[[^\[\]]*\]|[^\[\]])*)\]\([{SPACE}]*<?https?://[^{SPACE}<>]*?>?(?:[{SPACE}]+(?:'[^']*'|\x22[^\x22]*\x22))?[{SPACE}]*\)");
        Regex::new(&format!("^(?:{address}|{named})")).expect("a valid pattern")
    });
    let found = LINK.captures(text)?;
    Some((found.name("name").map_or(0..0, |name| name.range()), found.get(0)?.end()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `text` with what Discord hides of it as `▮`, and its code there told apart.
    fn shown(text: &str) -> String {
        let read = Read::new(text);
        let mut out = String::new();
        let mut last = 0;
        for at in read.spoilers {
            out.push_str(&text[last..at.start]);
            out.push('▮');
            last = at.end;
        }
        out + &text[last..]
    }

    #[test]
    fn a_spoiler_ends_at_the_next_mark() {
        for (text, is) in [
            ("a ||b|| c ||d", "a ▮ c ||d"),
            ("||1||||2||\n||3||", "▮▮\n▮"),
            ("|||a|||", "▮|"),
            ("|||||", "▮"),
            ("||||", "||||"),
            ("||C:\\a\\|| b", "▮ b"),
            ("||`a||` b||", "▮` b||"),
            ("a \\||b||", "a \\||b||"),
            ("||a\nb\n\nc||", "▮"),
        ] {
            assert_eq!(shown(text), is, "{text:?}");
        }
    }

    #[test]
    fn none_begins_in_code_or_a_link() {
        for (text, is) in [
            ("`||a||` ||b||", "`||a||` ▮"),
            ("``a ` ||b||`` ||c||", "``a ` ||b||`` ▮"),
            ("``||a||`", "``||a||`"),
            ("`||a||`` ||b||", "`▮`` ▮"),
            ("`a\n||b||`", "`a\n||b||`"),
            ("```\n||a||\n``` ||b||", "```\n||a||\n``` ▮"),
            ("```||a||", "```▮"),
            ("~~~\n||a||\n~~~", "~~~\n▮\n~~~"),
            ("https://x.example/||a|| ||b||", "https://x.example/||a|| ▮"),
            ("<https://x.example/>||a||", "<https://x.example/>▮"),
            ("[x](https://x.example/)||a||", "[x](https://x.example/)▮"),
            ("[||a||](https://x.example/ 'b') ||c||", "[▮](https://x.example/ 'b') ▮"),
        ] {
            assert_eq!(shown(text), is, "{text:?}");
        }
        assert_eq!(Read::new("`a` ||`b` c|| ``d``").code, [0..3, 6..9, 14..19]);
    }

    #[test]
    fn one_goes_no_further_than_what_it_begins_in() {
        for (text, is) in [
            ("**||a||** *||b||* __||c||__ _||d||_ ~~||e||~~", "**▮** *▮* __▮__ _▮_ ~~▮~~"),
            ("*||a* b||", "*||a* b||"),
            ("**a ||b** c|| d ||e||", "**a ||b** c▮e||"),
            ("a_b||c_d||", "a_b▮"),
            ("2 * 3 ||a* b||", "2 * 3 ▮"),
            ("\\*||a* b||", "\\*▮"),
            ("***||a*** b||", "***||a*** b||"),
            ("> a ||b\n> c|| d\ne||", "> a ▮ d\ne||"),
            ("> a ||b\nc||", "> a ||b\nc||"),
            (">>> a ||b\nc||", ">>> a ▮"),
            ("- a ||b\n  c|| d", "- a ▮ d"),
            ("- a ||b\nc|| d ||e||", "- a ||b\nc▮e||"),
            ("- a ||b\n- c||", "- a ||b\n- c||"),
            ("# a ||b\nc||", "# a ||b\nc||"),
            ("-# a ||b|| c", "-# a ▮ c"),
            ("a - ||b\nc||", "a - ▮"),
        ] {
            assert_eq!(shown(text), is, "{text:?}");
        }
    }

    #[test]
    fn both_ways_it_may_be_read_count() {
        for (text, is) in [
            // The items under one are in it, or on their own.
            ("- a ||b\n  - c|| d", "- a ▮ d"),
            ("- a || b\n  - ||c||", "- a ▮"),
            ("- a ||b\n - c\n- d||", "- a ||b\n - c\n- d||"),
            ("- a\n  - ||b\n c||", "- a\n  - ▮"),
            // A block begins in a style, or doesn't.
            ("**> a ||b\nc||**", "**> a ▮**"),
            ("*a\n- ||b\n- c||*", "*a\n- ▮*"),
            // An address of no kind that is known is a link, or isn't.
            ("<a||b:/c||>", "<a▮>"),
            ("[a||](b) c||", "[a▮"),
            ("[a||]( (b) 'c d' ) e||", "[a▮"),
            ("[a||]](b) c||", "[a▮"),
            ("[a||](b) c||](d) e||", "[a▮](d) e||"),
            // The line under a mark alone is that item's, or none's.
            ("- \n||\na||", "- \n▮"),
            // What a link's name hides is hidden, or not.
            ("[||a||](https://x.example/)", "[▮](https://x.example/)"),
            ("[a](\"||\") b ||c|| [||d||](e)", "[a](\"▮](e)"),
            // And both at once.
            ("- [a||](b) ||c\n  - d||", "- [a▮"),
        ] {
            assert_eq!(shown(text), is, "{text:?}");
            let secret = text.find("||").unwrap() + 2..text.rfind("||").unwrap();
            assert!(!surely_hides(text, &[secret]), "{text:?}");
        }
        for text in ["||a\n- b\n> c||", "- a ||b\n  c|| d\n- e", "- a\n  - ||b\n   c||", "**||a||**\n> b", "> - ||a||\n>   - b", "[a](b) ||c||", "[a](b [c||](d e) f||"] {
            let secret = text.find("||").unwrap() + 2..text.rfind("||").unwrap();
            assert!(surely_hides(text, &[secret]), "{text:?}");
        }
    }

    #[test]
    fn marks_in_a_token_are_none() {
        for text in ["¯\\_(ツ)_/¯ ||a_ b||", "<:a_b:123456789012345678> ||c_ d||", "<a:a_:123456789012345678> ||c_ d||", "</a_b c:123456789012345678> ||c_ d||"] {
            assert!(shown(text).ends_with('▮'), "{text:?} is {:?}", shown(text));
        }
        assert_eq!(shown("<a_b> ||c_ d||"), "<a_b> ||c_ d||");
    }

    // None of these may take longer than it takes to read them a few times over.
    #[test]
    fn no_text_takes_long_to_read() {
        for unit in ["<", "<a", "<a:", "<a> ", "||", "||a", "`", "`a``b```c", "```", "**", "**a", "*a", "*a **b ", "__a", "_a", "~~a", "\\", "> ", "> ||a\n", "- ", "- a\n", " - a\n", "- a\n  - b\n", "[", "[a", "[a](https://x.example/", "[a](", "[a](b( ", "[a](b 'c ", "[a [b] ", "https://x.example/ ", "<https://x", "<a:/", "***a "] {
            let text = unit.repeat(40_000 / unit.len());
            let started = std::time::Instant::now();
            Read::new(&text);
            assert!(started.elapsed().as_secs() < 5, "{unit:?} took {:?}", started.elapsed());
        }
    }
}
