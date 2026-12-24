//! What a file is called and typed as where only its name or its link says so.
//!
//! Discord types an upload by its FILENAME, not by any metadata. Blossom URLs are
//! content-addressed, so the last path segment is frequently a bare hex hash;
//! naming the file after it produces an unpreviewable attachment no matter how
//! correct the `m` field is. That field is the one that knows, because on an
//! encrypted attachment the served content-type describes the ciphertext.

use std::sync::LazyLock;

use concord::media::Imeta;
use regex::Regex;
use url::Url;

/// How Discord has a file covered: by the start of its name.
pub const COVERED: &str = "SPOILER_";

/// Extensions, by MIME. Only the types worth rendering inline are listed; the
/// fallback derives one from the subtype, which is right far more often than it
/// is wrong (`application/zip` -> `zip`) and harmless when it is.
const EXTENSION_BY_MIME: &[(&str, &str)] = &[
    ("image/jpeg", "jpg"),
    ("image/png", "png"),
    ("image/gif", "gif"),
    ("image/webp", "webp"),
    ("image/avif", "avif"),
    ("image/svg+xml", "svg"),
    ("video/mp4", "mp4"),
    ("video/webm", "webm"),
    ("video/quicktime", "mov"),
    ("audio/mpeg", "mp3"),
    ("audio/mp4", "m4a"),
    ("audio/ogg", "ogg"),
    ("audio/wav", "wav"),
    ("application/pdf", "pdf"),
];

/// The reverse, for URLs we can only type by looking at them.
const MIME_BY_EXTENSION: &[(&str, &str)] = &[
    ("jpg", "image/jpeg"),
    ("jpeg", "image/jpeg"),
    ("png", "image/png"),
    ("gif", "image/gif"),
    ("webp", "image/webp"),
    ("avif", "image/avif"),
    ("mp4", "video/mp4"),
    ("webm", "video/webm"),
    ("mov", "video/quicktime"),
    ("mp3", "audio/mpeg"),
    ("m4a", "audio/mp4"),
    ("ogg", "audio/ogg"),
    ("wav", "audio/wav"),
];

/// Trailing `.ext` of a filename or path segment.
static EXTENSION_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\.[A-Za-z0-9]{1,8}$").unwrap());

/// Longest filename handed to Discord's multipart upload.
const MAX_FILENAME_CHARS: usize = 96;

pub fn extension_for_mime(mime: &str) -> Option<String> {
    let ty = mime.split(';').next().unwrap_or("").trim().to_lowercase();
    if let Some((_, ext)) = EXTENSION_BY_MIME.iter().find(|(m, _)| *m == ty) {
        return Some((*ext).to_owned());
    }
    let subtype = ty.split('/').nth(1)?.split('+').next()?;
    let ok = (1..=8).contains(&subtype.len()) && subtype.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    ok.then(|| subtype.to_owned())
}

/// The MIME a URL's extension implies, for media types only.
pub fn mime_from_url(url: &str) -> Option<&'static str> {
    let parsed = Url::parse(url).ok()?;
    let last = parsed.path().rsplit('/').next().unwrap_or("");
    let ext = EXTENSION_RE.find(last)?.as_str()[1..].to_lowercase();
    MIME_BY_EXTENSION.iter().find(|(e, _)| *e == ext).map(|(_, m)| *m)
}

/// Append the extension a content-addressed blob URL is missing.
///
/// Blossom names blobs `/<sha256>`, and BUD-01 requires servers to serve the
/// same blob at `/<sha256>.<ext>` — so this costs nothing and buys the two
/// things that read the URL rather than the metadata: Discord's link unfurl and
/// Armada's extension sniffing, which is the only signal a bare URL in message
/// content carries.
pub fn with_extension(url: &str, mime: &str) -> String {
    let Some(ext) = extension_for_mime(mime) else { return url.to_owned() };
    let Ok(mut parsed) = Url::parse(url) else { return url.to_owned() };
    let last = parsed.path().rsplit('/').next().unwrap_or("");
    if last.is_empty() || EXTENSION_RE.is_match(last) {
        return url.to_owned();
    }
    let path = format!("{}.{ext}", parsed.path());
    parsed.set_path(&path);
    parsed.into()
}

/// A filename Discord will accept and can type, out of values the sender chose.
///
/// Both candidate sources — the imeta `name` field and the URL's last path
/// segment — are remote input that lands in a multipart `filename=` header, so
/// anything outside a conservative set is replaced: a quote or a newline there
/// rewrites the part header, and a `/` or a leading `..` is a path the far side
/// may honour. The extension is then supplied from the MIME if the name lacks
/// one, because that is what decides whether Discord previews the upload.
pub fn attachment_filename(file: &Imeta, mime: &str) -> String {
    // ASCII `\w`, as in JS: a Unicode class would let lookalikes through.
    static UNSAFE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^A-Za-z0-9_.\- ]+").unwrap());
    static LEADING: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[.\s]+").unwrap());

    let declared = file.name.as_deref().map(str::trim).filter(|d| !d.is_empty());
    let segment = last_path_segment(&file.url);
    let raw = declared.or((!segment.is_empty()).then_some(segment.as_str())).unwrap_or("file");
    let cleaned = UNSAFE.replace_all(raw, "_");
    let cleaned = LEADING.replace(&cleaned, "");
    let cleaned = cleaned.trim();
    let name = if cleaned.is_empty() { "file" } else { cleaned };
    // Everything left is ASCII, so byte slicing below is character slicing.
    let (stem, ext) = match EXTENSION_RE.find(name) {
        Some(found) => (&name[..found.start()], found.as_str().to_owned()),
        None => (name, format!(".{}", extension_for_mime(mime).as_deref().unwrap_or("bin"))),
    };
    let covered = if file.spoiler && !stem.starts_with(COVERED) { COVERED } else { "" };
    let stem = &stem[..stem.len().min(MAX_FILENAME_CHARS - covered.len() - ext.len())];
    format!("{covered}{}{ext}", if stem.is_empty() { "file" } else { stem })
}

fn last_path_segment(url: &str) -> String {
    Url::parse(url).map(|u| u.path().rsplit('/').next().unwrap_or("").to_owned()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extensions_and_mimes() {
        assert_eq!(extension_for_mime("image/jpeg; charset=x").as_deref(), Some("jpg"));
        assert_eq!(extension_for_mime("application/zip").as_deref(), Some("zip"));
        assert_eq!(extension_for_mime("application/ld+json").as_deref(), Some("ld"));
        assert_eq!(extension_for_mime("application/vnd.ms-excel"), None);
        assert_eq!(mime_from_url("https://b.example/abc.PNG?x=1"), Some("image/png"));
        assert_eq!(mime_from_url("https://b.example/abc"), None);
        assert_eq!(mime_from_url("not a url"), None);
    }

    #[test]
    fn with_extension_appends_only_when_the_last_segment_lacks_one() {
        let hash = "a".repeat(64);
        assert_eq!(
            with_extension(&format!("https://b.example/{hash}"), "image/png"),
            format!("https://b.example/{hash}.png")
        );
        assert_eq!(
            with_extension(&format!("https://b.example/{hash}?q=1"), "image/png"),
            format!("https://b.example/{hash}.png?q=1")
        );
        assert_eq!(with_extension("https://b.example/a.jpg", "image/png"), "https://b.example/a.jpg");
        assert_eq!(with_extension("https://b.example/dir/", "image/png"), "https://b.example/dir/");
        assert_eq!(with_extension("https://b.example/x", "application/vnd.ms-excel"), "https://b.example/x");
        assert_eq!(with_extension("nope", "image/png"), "nope");
    }

    #[test]
    fn filenames_are_sanitised() {
        let hash = "a".repeat(64);
        let named = |name: &str| Imeta { url: format!("https://b.example/{hash}"), name: Some(name.to_owned()), ..Default::default() };
        // Quotes, newlines and slashes cannot reach the multipart header.
        assert_eq!(attachment_filename(&named("ev\"il\r\nname.png"), "image/png"), "ev_il_name.png");
        assert_eq!(attachment_filename(&named("../../etc/passwd"), "image/png"), "_.._etc_passwd.png");
        assert_eq!(attachment_filename(&named("..hidden.gif"), "image/png"), "hidden.gif");
        // No declared name: the URL segment, typed from the MIME.
        assert_eq!(attachment_filename(&Imeta { name: None, ..named("") }, "image/png"), format!("{hash}.png"));
        assert_eq!(attachment_filename(&named("  "), ""), format!("{hash}.bin"));
        assert_eq!(attachment_filename(&Imeta { url: "bad".into(), ..named("...") }, "image/gif"), "file.gif");
        let long = attachment_filename(&named(&"x".repeat(300)), "image/webp");
        assert_eq!(long.len(), MAX_FILENAME_CHARS);
        assert!(long.ends_with(".webp"));
    }

    #[test]
    fn a_covered_file_is_named_as_one() {
        let named = |name: &str| attachment_filename(&Imeta { name: Some(name.to_owned()), spoiler: true, ..Default::default() }, "image/png");
        assert_eq!(named("cat.png"), "SPOILER_cat.png");
        assert_eq!(named("SPOILER_cat.png"), "SPOILER_cat.png");
        assert_eq!(named(".."), "SPOILER_file.png");
        let long = named(&"x".repeat(300));
        assert!(long.starts_with("SPOILER_x") && long.ends_with("x.png") && long.len() == MAX_FILENAME_CHARS, "{long}");
    }
}
