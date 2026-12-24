//! What a message hides on one side of the bridge, hidden on the other too, and what it
//! shows there shown.
//!
//! Both sides have `||spoilers||`, each with rules of its own for where one begins and
//! ends. So what is written for a side is read as that side reads it. A message goes as
//! it is if it hides as much there, else with its marks put apart, and else hidden whole.

use std::borrow::Cow;
use std::ops::Range;
use std::sync::LazyLock;

use concord::markdown::{code_ranges, is_blank, is_space, within};
use concord::reader::{hidden, place, read_surely, shown};
use concord::times::{take_times, time_codes, utc_text};
use regex::Regex;

use crate::reader::{Read, hides, surely_hides};

/// A space that isn't seen, to keep apart what would be read as one.
const BREAKER: char = '\u{200B}';

/// Armada's `text` for Discord, without the white space around it, which Discord drops. It
/// may be `loose` ([`concord::drawn::is_loose`]). `name` puts names in place of the members
/// that a text without code mentions.
pub fn hide_natively(text: &str, loose: bool, name: impl Fn(&str) -> String) -> String {
    let mut hidden = hidden(text, loose);
    let text = &*with_escapes(text, &mut hidden);
    // What is code to Discord too, which a `~~~` never begins.
    let code: Vec<_> = code_ranges(text).into_iter().filter(|at| text[at.start..].starts_with('`')).collect();
    // To Armada these are spaces, but Discord ends a line at the one and drops the other.
    let text = &*text.replace(['\r', '\x0C'], " ");
    let all = text.len() - text.trim_start().len()..text.trim_end().len();
    if all.is_empty() {
        return String::new();
    }

    let (mut out, mut meant) = (String::with_capacity(text.len()), Vec::with_capacity(hidden.len()));
    let mut last = all.start;
    for at in hidden.iter().map(|at| unmarked(text, at)) {
        named(text, last..at.start, &code, &name, &mut out);
        let from = out.len();
        named(text, at.clone(), &code, &name, &mut out);
        meant.push(from..out.len());
        last = at.end;
    }
    named(text, last..all.end, &code, &name, &mut out);
    if surely_hides(&out, &meant) {
        return out;
    }

    let (mut out, mut meant) = (String::with_capacity(text.len() + 8 * hidden.len()), Vec::with_capacity(hidden.len()));
    let mut last = all.start;
    for mut at in hidden {
        // A mark in code opens nothing: what is hidden begins after that.
        if within(&code, at.start) {
            at.start = code[code.partition_point(|code| code.end <= at.start)].end;
        }
        if at.is_empty() {
            continue;
        }
        show(text, last..at.start, &code, &name, &mut out);
        // A backslash, as a table has before each mark, would undo it.
        if ends_in_escape(&out) {
            out.pop();
        }
        apart("||", &mut out);
        let from = out.len();
        let mut said = String::new();
        named(text, unmarked(text, &at), &code, &name, &mut said);
        said.split_inclusive('|').for_each(|part| apart(part, &mut out));
        meant.push(from..out.len());
        apart("||", &mut out);
        last = at.end;
    }
    show(text, last..all.end, &code, &name, &mut out);
    if surely_hides(&out, &meant) {
        return out;
    }

    let mut said = String::new();
    named(text, all, &code, &name, &mut said);
    all_hidden(&said)
}

/// Armada's `text` with a backslash before each mark that it shows as typed and Discord
/// would take for one, as in `5*4*3`. What is `hidden` in it moves along.
fn with_escapes(text: &str, hidden: &mut [Range<usize>]) -> String {
    let mut marks = shown(text, &['*', '_', '~', '`', '\\']);
    let mut text = text.to_owned();
    // Without those, others may pair, though not for ever.
    for all in [false, false, false, true] {
        let taken = if marks.is_empty() { Vec::new() } else { Read::new(&text).marks };
        let (mut now, mut left): (Vec<_>, Vec<_>) = marks.into_iter().partition(|at| taken.binary_search(at).is_ok());
        if now.is_empty() {
            break;
        }
        if all {
            now.append(&mut left);
            now.sort_unstable();
        }
        let moved = |at: usize| at + now.partition_point(|mark| *mark < at);
        hidden.iter_mut().for_each(|at| *at = moved(at.start)..moved(at.end));
        marks = left.into_iter().map(moved).collect();
        let (mut out, mut last) = (String::with_capacity(text.len() + now.len()), 0);
        for at in now {
            out.extend([&text[last..at], "\\"]);
            last = at;
        }
        text = out + &text[last..];
    }
    text
}

/// `said` hidden whole, each `||` in it put apart.
pub(crate) fn all_hidden(said: &str) -> String {
    let mut out = "||".to_owned();
    said.split_inclusive('|').for_each(|part| apart(part, &mut out));
    apart("||", &mut out);
    out
}

/// What of `text` is between the marks that `at` has too. In a table each has a
/// backslash before it, of which the first is none of that.
fn unmarked(text: &str, at: &Range<usize>) -> Range<usize> {
    let what = &text[at.clone()];
    let what = what.strip_prefix("||").or(what.strip_prefix(r"|\|")).unwrap_or(what);
    let start = at.end - what.len();
    let what = what.strip_suffix(r"\|\|").or(what.strip_suffix("||")).unwrap_or(what);
    start..start + what.len()
}

/// Adds `part`, but not so that a `|` it starts with makes a mark with one before it.
fn apart(part: &str, out: &mut String) {
    if part.starts_with('|') && out.ends_with('|') {
        out.push(BREAKER);
    }
    out.push_str(part);
}

/// Whether a backslash at the end of `text` escapes what follows it.
pub(crate) fn ends_in_escape(text: &str) -> bool {
    text.bytes().rev().take_while(|b| *b == b'\\').count() % 2 == 1
}

/// What `text` says at `at`, in parts: each what is not in `code`, and the code after it.
fn parts<'a>(text: &'a str, at: Range<usize>, code: &'a [Range<usize>]) -> impl Iterator<Item = (&'a str, &'a str)> {
    let code = &code[code.partition_point(|code| code.start < at.start)..];
    let mut last = at.start;
    code.iter().take_while(move |code| code.end <= at.end).cloned().chain(std::iter::once(at.end..at.end)).map(move |code| (&text[std::mem::replace(&mut last, code.end)..code.start], &text[code]))
}

/// Adds what `text` says at `at`, with names but in `code`.
fn named(text: &str, at: Range<usize>, code: &[Range<usize>], name: &impl Fn(&str) -> String, out: &mut String) {
    parts(text, at, code).for_each(|(said, code)| out.extend([&*name(said), code]));
}

/// Adds so what is not to be hidden: without a `||` in it, nor a backtick that could begin
/// code.
fn show(text: &str, at: Range<usize>, code: &[Range<usize>], name: &impl Fn(&str) -> String, out: &mut String) {
    for (said, code) in parts(text, at, code) {
        let said = name(said);
        without_marks(&said, out);
        // To Discord a link goes on over the mark or the code after it.
        if said.rsplit(is_space).next().is_some_and(|word| word.contains("://")) {
            out.push(' ');
        }
        out.push_str(code);
    }
}

/// Adds `said` without a `||`, nor a backtick that could begin code.
fn without_marks(said: &str, out: &mut String) {
    for (i, c) in said.char_indices() {
        match c {
            '|' => apart("|", out),
            '`' if !ends_in_escape(&said[..i]) => out.push_str("\\`"),
            _ => out.push(c),
        }
    }
}

/// How a message from Discord is written, each for when Armada would show what the one
/// before is to hide.
#[derive(Clone, Copy, PartialEq)]
enum Care {
    /// As it is.
    None,
    /// With nothing that is a mark, code or a table only to Armada.
    Marks,
    /// So, and each line of a spoiler hidden on its own.
    Lines,
}

/// Discord's `text` for Armada, between what goes `before` and `after` it on lines of
/// their own. `name` puts names in place of the ids that a text without code has.
pub fn hide_on_armada(text: &str, name: impl Fn(&str) -> String, before: &str, after: &str) -> String {
    // As Discord's client has it.
    let text = &*text.replace("\r\n", "\n").replace('\r', "\n").replace('\x0C', "");
    let read = Read::new(text);
    let first = if before.is_empty() || text.trim().is_empty() { before.to_owned() } else { format!("{before}\n") };
    let whole = |mut said: String| {
        if !after.is_empty() {
            said.extend([if said.is_empty() { "" } else { "\n" }, after]);
        }
        said
    };
    for care in [Care::None, Care::Marks, Care::Lines] {
        let (mut out, mut meant) = (first.clone(), Vec::with_capacity(read.spoilers.len() + 1));
        meant.push(0..before.len());
        let mut last = 0;
        for at in &read.spoilers {
            say(text, last..at.start, &read.code, care, &name, &mut out);
            hide(text, at.start + 2..at.end - 2, &read.code, care, &name, &mut out, &mut meant);
            last = at.end;
        }
        say(text, last..text.len(), &read.code, care, &name, &mut out);
        let said = whole(out);
        if armada_hides(&said, &meant) && (read.spoilers.is_empty() || is_sure(&said)) {
            return said;
        }
    }
    // On one line, where no block of either side can end it, and without code.
    let mut out = first + "||";
    name(text).trim().replace('\n', " ").replace('`', "").split_inclusive('|').for_each(|part| apart(part, &mut out));
    close(&mut out);
    whole(out)
}

/// Whether Armada hides all that `said` says in `meant`, once its times are written out:
/// as they are, and with a mark on either side of each, which is no letter, as neither is
/// what a time's code begins and ends with.
fn armada_hides(said: &str, meant: &[Range<usize>]) -> bool {
    if !hides(&hidden(said, false), said, meant) {
        return false;
    }
    let times = time_codes(said);
    if times.is_empty() {
        return true;
    }
    let place = |at: usize| times.iter().take_while(|time| time.at.end <= at).fold(at, |place, time| place + utc_text(time.unix).map_or(0, |text| text.len()) - time.at.len());
    let meant: Vec<_> = meant.iter().map(|at| place(at.start)..place(at.end)).collect();
    let said = take_times(said).0;
    hides(&hidden(&said, false), &said, &meant)
}

/// Whether there is no telling what `said` says another way: a link that Armada may take for
/// text has marks that could pair with a spoiler's.
fn is_sure(said: &str) -> bool {
    [said, &take_times(said).0].into_iter().all(|said| read_surely(said).is_some())
}

/// Adds what Discord hides at `at`, hidden, and to `meant` where that is.
fn hide(text: &str, at: Range<usize>, code: &[Range<usize>], care: Care, name: &impl Fn(&str) -> String, out: &mut String, meant: &mut Vec<Range<usize>>) {
    /// What begins a line that isn't text, or not yet.
    static BLOCK: LazyLock<Regex> = LazyLock::new(|| Regex::new("^(?: |>{1,3} |[*-] |[0-9]+[.] |#{1,3} |-# )*").expect("a valid pattern"));
    if care != Care::Lines {
        out.push_str("||");
        let from = out.len();
        say(text, at, code, care, name, out);
        meant.push(from..out.len());
        if care == Care::None { out.push_str("||") } else { close(out) }
        return;
    }
    for (i, line) in text[at].split('\n').enumerate() {
        let mark = if i == 0 { 0 } else { BLOCK.find(line).map_or(0, |mark| mark.end()) };
        if i > 0 {
            out.push('\n');
        }
        out.push_str(&line[..mark]);
        if !line[mark..].trim().is_empty() {
            apart("||", out);
            let from = out.len();
            without_marks(&name(&line[mark..]), out);
            meant.push(from..out.len());
            close(out);
        }
    }
}

/// Ends a spoiler, which on Armada a backslash before the mark would keep open.
fn close(out: &mut String) {
    if ends_in_escape(out) {
        out.push(BREAKER);
    }
    apart("||", out);
}

/// Adds what Discord says at `at`, with names but in `code`, and with as much `care`.
fn say(text: &str, at: Range<usize>, code: &[Range<usize>], care: Care, name: &impl Fn(&str) -> String, out: &mut String) {
    for (said, code) in parts(text, at, code) {
        for line in said.split_inclusive('\n') {
            let below = &text[place(text, line).end..];
            let named = &*name(line);
            let begins = out.is_empty() || out.ends_with('\n');
            let is_block = || match care {
                Care::None => is_table_on_armada(line) && is_short(line, below),
                _ => is_table_on_armada(line) || line.starts_with("~~~"),
            };
            if begins && (is_block_on_armada(named, out) || is_block()) {
                out.push(BREAKER);
            }
            if care == Care::None { out.push_str(named) } else { without_marks(named, out) }
        }
        let code = &*code_on_armada(code);
        let there = code_ranges(code);
        let is_whole = || code.char_indices().all(|(at, c)| c == '\n' || within(&there, at));
        if care == Care::None || is_whole() { out.push_str(code) } else { without_marks(code, out) }
    }
}

/// Whether `line`, which is text to Discord, is an item of a list to Armada, or makes a
/// heading of the line above, with which `before` it ends.
fn is_block_on_armada(line: &str, before: &str) -> bool {
    static ITEM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[ \t]*(?:\+|[0-9]{1,9}\))[ \t]").expect("a valid pattern"));
    static UNDERLINE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^ {0,3}(?:-{3,}|={3,})\s*$").expect("a valid pattern"));
    ITEM.is_match(line) || UNDERLINE.is_match(line) && before.lines().next_back().is_some_and(|above| !is_blank(above))
}

/// Whether `line`, which is text to Discord, makes a table of the line above to Armada.
fn is_table_on_armada(line: &str) -> bool {
    line.contains('-') && line.contains('|') && line.chars().all(|c| is_space(c) || matches!(c, '-' | '|' | ':'))
}

/// Whether that has a row `below` it with more cells, which Armada leaves out.
fn is_short(line: &str, below: &str) -> bool {
    let bars = |line: &str| line.matches('|').count();
    below.lines().map(bars).take_while(|row| *row > 0).any(|row| row > bars(line))
}

/// Discord's `code` as Armada has it, where none goes on into another line or is between two
/// backticks at either end, and no language has a `#` or a `.` in its name.
fn code_on_armada(code: &str) -> Cow<'_, str> {
    static LANGUAGE: LazyLock<Regex> = LazyLock::new(|| Regex::new("^```([A-Za-z0-9_+.#-]*[.#][A-Za-z0-9_+.#-]*)\n").expect("a valid pattern"));
    if let Some(named) = LANGUAGE.captures(code) {
        let language = named[1].to_ascii_lowercase().replace('#', "sharp").replace('.', "");
        return format!("```{language}\n{}", &code[named[0].len()..]).into();
    }
    let between = |mark: &str| code.strip_prefix(mark).and_then(|said| said.strip_suffix(mark));
    let said = between("``").or_else(|| between("`")).filter(|said| !is_blank(said) && !code.starts_with("```"));
    let Some(said) = said.filter(|said| said.contains('\n') || !said.contains('`')) else { return code.into() };
    let line = |line: &str| if is_blank(line) { line.to_owned() } else { format!("`{}`", line.replace('`', "'")) };
    said.split('\n').map(line).collect::<Vec<_>>().join("\n").into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_armada_hides_discord_hides() {
        for (text, native) in [
            // As it is, where that hides as much.
            ("a ||b|| c ||d\n> e||", "a ||b|| c ||d\n> e||"),
            ("||a||||b||", "||a||||b||"),
            ("|||a|||", "|||a|||"),
            ("`a || b` ||c||", "`a || b` ||c||"),
            ("- a\n  b ||c\n  d||", "- a\n  b ||c\n  d||"),
            ("a ||b|| `c` \\` d", "a ||b|| `c` \\` d"),
            // Discord closes a spoiler at the next `||`, in code or escaped or not.
            ("||`a || b`||", "||`a |\u{200B}| b`||"),
            ("||a \\|| b||", "||a \\|\u{200B}| b||"),
            // What shows isn't a mark, nor what would take one for its own.
            ("a \\\\|| b\n||c||", "a \\\\|| b\n||c||"),
            ("~~~\n~~ || `a`\n~~~\n||b||", "~~~\n~~ |\u{200B}| \\`a\\`\n~~~\n||b||"),
            ("a ` b\n||c ` d||", "a \\` b\n||c \\` d||"),
            ("https://x.example/||a||", "https://x.example/ ||a||"),
            ("https://x.example/\u{85}||a||", "https://x.example/\u{85} ||a||"),
            ("https://x.example/`a || b` ||c||", "https://x.example/ `a || b` ||c||"),
            ("| a |\n| - |\n| \\|\\|b\\|\\| c |", "| a |\n| - |\n| ||b|| c |"),
            // Marks that may pair one way or another hide all from the first to the last.
            ("`a || b` magnet:?c_d ||_e|| f", "`a || b`|| magnet:?c_d |\u{200B}|_e|| f"),
            // A style would end the spoiler begun in it there, and a block does.
            ("*||a* b|| c", "\\*||a\\* b|| c"),
            ("> a ||b\n>\n> c||", "||> a |\u{200B}|b\n>\n> c|\u{200B}|\u{200B}||"),
            // What is a link's name to Discord may go as it is typed.
            ("[a||]() b||", "||[a|\u{200B}|]() b|\u{200B}|\u{200B}||"),
            // Nothing is hidden, so nothing changes.
            ("`a || b` c \\||e||", "`a || b` c \\||e||"),
            // White space around it goes, and with it what kept it from being a quote.
            ("  a ||b||\n", "a ||b||"),
            ("\t> a ||b\nc||", "||> a |\u{200B}|b\nc|\u{200B}|\u{200B}||"),
            (" \n", ""),
        ] {
            assert_eq!(hide_natively(text, false, str::to_owned), native, "{text:?}");
        }
        // To Armada a style may end within the first spoiler, which makes one of what is after.
        assert_eq!(hide_natively("_a ||b_c d|| e ||f", true, str::to_owned), "_a ||b_c d|\u{200B}| e ||f");
    }

    #[test]
    fn what_armada_shows_discord_shows() {
        for (text, native) in [
            ("5*4*3 a*b", "5\\*4\\*3 a*b"),
            ("2*(3+4)*5", "2\\*(3+4)\\*5"),
            ("a*b*c*d*e", "a\\*b\\*c\\*d\\*e"),
            // It has a style of its own once the second is none, but not the first.
            ("__7) _:_", "\\_\\_7) _:_"),
            ("*a\nb*", "\\*a\nb\\*"),
            ("\\: \\é \\* \\a", "\\\\: \\\\é \\* \\a"),
            // As it is, where both have a style, or neither.
            ("*a* **b** __c__ ~~d~~ snake_case_x 2 * 3 * 4", "*a* **b** __c__ ~~d~~ snake_case_x 2 * 3 * 4"),
            ("`5*4*3` https://x.example/5*4*3 <:a_b_c:123456789012345678>", "`5*4*3` https://x.example/5*4*3 <:a_b_c:123456789012345678>"),
            ("\u{AF}\\_(ツ)_/\u{AF}", "\u{AF}\\_(ツ)_/\u{AF}"),
            // No code goes on into another line.
            ("it`s 5\nand that`s *it*", "it\\`s 5\nand that\\`s *it*"),
            ("`a` ``b`` ```\nc\n```", "`a` ``b`` ```\nc\n```"),
            // What it takes as a whole is text, unless it is a web address.
            ("cashuBo2FteBtodHRwczovL21pbnQ_YWJj_-x #a_b", "cashuBo2FteBtodHRwczovL21pbnQ\\_YWJj\\_-x #a_b"),
            ("magnet:?xt=a.b/_c_ https://x.example/_a_", "magnet:?xt=a.b/\\_c\\_ https://x.example/_a_"),
        ] {
            assert_eq!(hide_natively(text, false, str::to_owned), native, "{text:?}");
        }
    }

    #[test]
    fn what_discord_shows_armada_shows() {
        for (text, armada) in [
            // No heading of the line above, but a rule between two texts is.
            ("Rules\n---\nBe nice\n===", "Rules\n\u{200B}---\nBe nice\n\u{200B}==="),
            ("a\n\n---\nb", "a\n\n---\nb"),
            ("+ added\n- removed\n  1) a\n+1", "\u{200B}+ added\n- removed\n\u{200B}  1) a\n+1"),
            ("``a`` ``a`b`` ```a```", "`a` ``a`b`` ```a```"),
            ("```c#\n+ a\n```\n```ASP.NET\nb```", "```csharp\n+ a\n```\n```aspnet\nb```"),
            ("```c++\na```", "```c++\na```"),
            // Code is a line's there.
            ("`__init__\n__main__` a", "`__init__`\n`__main__` a"),
            ("``a`b\n\nc``", "`a'b`\n\n`c`"),
            // Nor has a table's row more than its first.
            ("a | b\n---|---\n1 | 2", "a | b\n---|---\n1 | 2"),
            ("a | b\n---|---\n1 | 2\n1 | 2 | 3", "a | b\n\u{200B}---|---\n1 | 2\n1 | 2 | 3"),
            ("a | b\n---|---\n1 | 2\n\n1 | 2 | 3", "a | b\n---|---\n1 | 2\n\n1 | 2 | 3"),
        ] {
            assert_eq!(hide_on_armada(text, str::to_owned, "", ""), armada, "{text:?}");
        }
        assert_eq!(hide_on_armada("===\na", str::to_owned, "||b||", ""), "||b||\n\u{200B}===\na");
    }

    #[test]
    fn a_name_undoes_no_spoiler() {
        for (name, text, native) in [
            ("Bob", "@1 ||@1|| `@1`", "Bob ||Bob|| `@1`"),
            ("x\\|", "||@1|secret||", "||x\\|\u{200B}|secret||"),
            ("a`b", "`@1` ||secret||", "`@1` ||secret||"),
            ("https://x.example", "@1||secret||", "https://x.example ||secret||"),
            ("a||b", "@1 ||secret||", "a|\u{200B}|b ||secret||"),
        ] {
            assert_eq!(hide_natively(text, false, |said| said.replace("@1", name)), native, "{text:?}");
        }
    }

    #[test]
    fn what_discord_hides_armada_hides() {
        let name = |text: &str| text.replace("<@1>", "@Bob");
        for (text, armada) in [
            // As it is, where that hides as much.
            ("a ||b <@1>|| <@1> `<@1>`", "a ||b @Bob|| @Bob `<@1>`"),
            ("a || b", "a || b"),
            ("||a\n> b|| c", "||a\n> b|| c"),
            // Side by side, as in Minesweeper.
            ("||1||||2||\n||3||", "||1||\u{200B}||2||\n||3||"),
            ("|||a|||", "|||a|||"),
            ("||C:\\a\\|| b", "||C:\\a\\\u{200B}|| b"),
            // What only Armada has.
            ("~~~\n||a||\n~~~", "\u{200B}~~~\n||a||\n\u{200B}~~~"),
            ("| a | b |\n|-|-|\n| c ||d|| | e |", "| a | b |\n\u{200B}|-|-|\n| c ||d|| | e |"),
            ("`||a||`` b", "\\`||a||\\`\\` b"),
            ("``a`` ||b|| `", "`a` ||b|| `"),
            // It hides no more than a line of a list.
            ("- a ||b\n  c|| d", "- a ||b||\n  ||c|| d"),
            // It may take this for no token, and its `_` for a mark.
            ("||a|| magnet:?xt=b_c", "||\u{200B}|\u{200B}|a|\u{200B}| magnet:?xt=b_c||"),
            ("a magnet:?xt=b_c", "a magnet:?xt=b_c"),
            // Nor what a link's name has.
            ("[||a||](https://x.example/) `b`\nc", "||[|\u{200B}|a|\u{200B}|](https://x.example/) b c||"),
        ] {
            assert_eq!(hide_on_armada(text, name, "", ""), armada, "{text:?}");
        }
        // A style ends at a time that is written out, though not at its code.
        let text = "_a) *b*_ ~~**c *d e* f*** ___g__ <t:1618953687:R>_ <@1> _||secret|| i_~~";
        let said = take_times(&hide_on_armada(text, |said| said.replace("<@1>", "a b||c"), "", "")).0;
        let secret = said.find("secret").unwrap();
        let meant = secret..secret + 6;
        assert!(hides(&hidden(&said, false), &said, std::slice::from_ref(&meant)), "{said:?}");
        // Nor does one go on a word, for the marks that Armada puts around it.
        let text = "_a https://x.example/b_c ||d_<t:1618953600:R> e|| f ||g";
        assert_eq!(hide_on_armada(text, name, "", ""), "_a https://x.example/b_c ||d_<t:1618953600:R> e|| f |\u{200B}|g");
        assert_eq!(hide_on_armada("- a ||b\r\nc|| d\re", name, "", ""), "- a ||b\nc|| d\ne");
        assert_eq!(hide_on_armada("a", name, "||b||", "c"), "||b||\na\nc");
        assert_eq!(hide_on_armada("", name, "||b||", ""), "||b||");
        assert_eq!(hide_on_armada("||a||||b||", name, "||c||", "d"), "||c||\n||a||\u{200B}||b||\nd");
    }
}
