//! Checks the text of an issue, pull request or comment against the asset
//! policy: no titles, no game media or files, no executable fingerprints.
//!
//! The repository check (`policy.rs`) covers files; this covers what people
//! write on the tracker, where screenshots, save files and title names arrive.

use std::io::Read;
use std::path::Path;

use anyhow::{Context, Result, bail};

use crate::policy::{longest_encoded_run, restricted_terms};

/// GitHub attachment URL paths, split so the repository check can scan this file.
const ASSETS: &str = concat!("github.com/user-", "attachments/assets/");
const FILES: &str = concat!("github.com/user-", "attachments/files/");

/// Longest hex/base64 run accepted before it reads as pasted data.
const MAX_ENCODED_RUN: usize = 512;

/// Hosts used to share builds, dumps and saves. A link to one is never needed
/// to report a translation-layer bug.
const SHARING_HOSTS: &[&str] = &[
    "mega.nz",
    "mediafire.com",
    "gofile.io",
    "pixeldrain.com",
    "1fichier.com",
    "rapidgator.net",
    "uploadhaven.com",
    "krakenfiles.com",
];

/// Hosts commonly used to embed screenshots, galleries and video clips.
const MEDIA_HOSTS: &[&str] = &[
    "youtube.com",
    "youtu.be",
    "imgur.com",
    "vimeo.com",
    "giphy.com",
    "streamable.com",
    "twitch.tv",
    "dailymotion.com",
];

/// Attachment types that carry game data rather than a report: saves,
/// executables, packages, archives, shader binaries and captures. Logs (`.txt`,
/// `.log`) and plain text stay allowed.
const FORBIDDEN_ATTACHMENTS: &[&str] = &[
    // Save data.
    "sav",
    "save",
    // Executables and libraries.
    "exe",
    "dll",
    "sys",
    // Console and Store packages.
    "xvc",
    "xvd",
    "msixvc",
    "appx",
    "msix",
    "appxbundle",
    "msixbundle",
    // Archives, which can hold any of the above.
    "zip",
    "7z",
    "rar",
    "tar",
    // Compressed tarballs: `.tar.gz` is checked as `gz`.
    "tgz",
    "gz",
    "bz2",
    "xz",
    // Compiled shaders and GPU captures, which embed the game's code and assets.
    "dxil",
    "dxbc",
    "cso",
    "metallib",
    "gputrace",
    // Crash dumps, which hold process memory.
    "dmp",
];

/// What a report must not contain, one line per problem; empty when clean.
/// `terms` are lowercased restricted identifiers (see `restricted_terms`).
pub fn check(text: &str, terms: &[String]) -> Vec<String> {
    let mut problems = Vec::new();
    let lower = text.to_lowercase();
    if terms.iter().any(|t| lower.contains(t.as_str())) {
        // Never echo the term: the comment that reports it is public.
        problems.push("names a restricted title or identifier".to_owned());
    }
    if has_markdown_image(&lower)
        || ["<img", "<video", "<picture", "<iframe"]
            .iter()
            .any(|t| lower.contains(t))
    {
        problems.push("embeds an image or video".to_owned());
    }
    if lower.contains(ASSETS) {
        problems.push("attaches an image or video".to_owned());
    }
    let urls: Vec<&str> = lower
        .match_indices("http")
        .map(|(at, _)| &lower[at..])
        .filter(|u| u.starts_with("https://") || u.starts_with("http://"))
        .filter_map(|u| {
            u.split(|c: char| {
                c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | ')' | ']' | '`')
            })
            .next()
        })
        .collect();
    let media = [
        ".png", ".jpg", ".jpeg", ".gif", ".webp", ".mp4", ".webm", ".mov", ".mp3", ".wav", ".ogg",
        ".flac", ".m4a", ".aac", ".opus",
    ];
    if urls
        .iter()
        .any(|u| media.iter().any(|e| url_path(u).ends_with(e)))
    {
        problems.push("links to an image, video or audio file".to_owned());
    }
    if urls.iter().any(|u| {
        let host = host(u);
        MEDIA_HOSTS
            .iter()
            .any(|media_host| host == *media_host || host.ends_with(&format!(".{media_host}")))
    }) {
        problems.push("links to a hosted image or video".to_owned());
    }
    let attached = urls.iter().find_map(|u| {
        let (_, ext) = u
            .contains(FILES)
            .then(|| url_path(u).rsplit_once('.'))
            .flatten()?;
        FORBIDDEN_ATTACHMENTS.contains(&ext).then_some(ext)
    });
    if let Some(ext) = attached {
        problems.push(format!(
            "attaches a .{ext} file, a type that can carry game data"
        ));
    }
    if lower.contains("magnet:?") || urls.iter().any(|u| url_path(u).ends_with(".torrent")) {
        problems.push("links to a torrent".to_owned());
    }
    if urls.iter().any(|u| SHARING_HOSTS.contains(&host(u))) {
        problems.push("links to a file-sharing host".to_owned());
    }
    // 64 hex digits standing alone: a SHA-256, the usual executable fingerprint.
    // Commit ids (40) and 16-digit pipeline hashes stay allowed.
    if lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|w| w.len() == 64 && w.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        problems.push("contains a SHA-256-shaped fingerprint (executable hash?)".to_owned());
    }
    if longest_encoded_run(text.as_bytes()).is_some_and(|run| run > MAX_ENCODED_RUN) {
        problems.push("contains a long encoded run (pasted data?)".to_owned());
    }
    problems
}

/// A URL's path without its query, fragment or trailing sentence punctuation,
/// so `…/build.exe?download=1` and a sentence ending `…/build.exe.` both end
/// in `.exe`.
fn url_path(url: &str) -> &str {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    path.trim_end_matches(['.', ',', ';', ':', '!'])
}

/// The host a lowercased `http(s)` URL points at, as `SHARING_HOSTS` spells it.
fn host(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    // The authority ends at a path, query or fragment. Within it the host sits
    // after any `user:password@` and before any `:port`, so strip in that order.
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_and_port = authority.rsplit('@').next().unwrap_or("");
    host_and_port
        .split(':')
        .next()
        .unwrap_or("")
        .trim_end_matches(['.', ',', ';', '!'])
        .trim_start_matches("www.")
}

/// A reference label as CommonMark compares it: trimmed, with each run of
/// whitespace collapsed to one space.
fn collapse_whitespace(label: &str) -> String {
    label.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A Markdown image: inline `![alt](url)`, or reference-style `![alt][ref]`,
/// `![alt][]` or `![alt]` whose `[ref]: url` definition is in the text. The
/// `![` alone also starts Rust's `vec![…]` and Objective-C's `![obj message]`,
/// which reports quote often, and a reference with no definition renders as
/// plain text. `text` is lowercased, as reference labels match without case.
fn has_markdown_image(text: &str) -> bool {
    text.match_indices("![").any(|(at, _)| {
        let rest = &text[at + 2..];
        let Some(end) = rest.find(['\n', ']']) else {
            return false;
        };
        let (alt, after) = (&rest[..end], &rest[end..]);
        let Some(after) = after.strip_prefix(']') else {
            return false;
        };
        let after = after.trim_start();
        if after.starts_with('(') {
            return true;
        }
        let label = match after.strip_prefix('[') {
            Some(r) => match r.find(['\n', ']']) {
                Some(0) if r.starts_with(']') => alt,
                Some(e) if r[e..].starts_with(']') => &r[..e],
                _ => return false,
            },
            None => alt,
        };
        let label = collapse_whitespace(label);
        !label.is_empty()
            && text.match_indices("]:").any(|(end, _)| {
                text[..end]
                    .rsplit_once('[')
                    .is_some_and(|(_, defined)| collapse_whitespace(defined) == label)
            })
    })
}

/// `cargo xtask report-lint [FILE]`: reads FILE, or stdin, and fails with one
/// `POLICY:` line per problem.
pub fn run(file: Option<&Path>) -> Result<()> {
    let text = match file {
        Some(path) => {
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?
        }
        None => {
            let mut s = String::new();
            std::io::stdin()
                .read_to_string(&mut s)
                .context("reading stdin")?;
            s
        }
    };
    let problems = check(&text, &restricted_terms()?);
    if problems.is_empty() {
        println!("report policy: ok");
        return Ok(());
    }
    for p in &problems {
        println!("POLICY: {p}");
    }
    bail!(
        "{} report-policy problem(s); see docs/asset-policy.md",
        problems.len()
    )
}

#[cfg(test)]
mod tests {
    use super::{ASSETS, FILES, check};

    fn clean(text: &str) -> bool {
        check(text, &[]).is_empty()
    }

    #[test]
    fn accepts_an_ordinary_report() {
        let report = "Running a retail GDK title at commit 101846b (preset balanced):\n\
            `MACBOX_HALVES_ORDER=1`, pipeline 0123456789abcdef faults.\n\
            Log: https://{FILES}123/run.log\n\
            See https://github.com/srt54558/macbox-gdk/issues/62 and commit 4e1abd0bb64a15f70c00474cc4098d5a3c090eac.";
        assert_eq!(
            check(&report.replace("{FILES}", FILES), &[]),
            Vec::<String>::new()
        );
    }

    #[test]
    fn finds_restricted_terms_without_naming_them() {
        let terms = vec!["examplequest".to_owned()];
        let problems = check("Tested ExampleQuest on an M3", &terms);
        assert_eq!(problems.len(), 1);
        assert!(!problems[0].contains("examplequest"), "{problems:?}");
        assert!(check("Tested a retail title", &terms).is_empty());
    }

    #[test]
    fn rejects_screenshots_and_videos() {
        assert!(!clean(&format!("![image](https://{ASSETS}abc)")));
        assert!(!clean(&format!("https://{ASSETS}0b1c-22")));
        assert!(!clean("<img src=x>"));
        // Code quoted in reports is not an image.
        assert!(clean(
            "let v = vec![1, 2];\nif (!x || ![obj serializeToURL:url error:&e]) {}"
        ));
        // Built at run time so this file passes the repository's media check.
        assert!(!clean(&format!(
            "see https://example.org/frame.{}?raw=1",
            "png"
        )));
        assert!(!clean(&format!("clip: https://example.org/run.{}", "mp4")));
    }

    #[test]
    fn rejects_hosted_media_pages_without_file_extensions() {
        for url in [
            format!("https://{}/watch?v=abc", "youtube.com"),
            format!("https://{}/abc123", "youtu.be"),
            format!("https://{}/a/gallery", "imgur.com"),
            format!("https://{}/watch/abc", "clips.twitch.tv"),
        ] {
            assert!(!clean(&url), "{url}");
        }
        assert!(clean("https://example.org/a-discussion-about-youtube.com"));
    }

    #[test]
    fn rejects_reference_style_images() {
        let def = format!("[shot]: https://{ASSETS}abc");
        assert!(!clean(&format!("crash: ![frame][shot]\n\n{def}")));
        assert!(!clean(&format!("crash: ![shot][]\n\n{def}")));
        assert!(!clean(&format!("crash: ![Shot]\n\n{def}")));
        assert!(!clean(&format!("crash: ![frame] [shot]\n\n{def}")));
        assert!(!clean(&format!("crash: ![frame]\n [shot]\n\n{def}")));
        // Without a definition the brackets render as text, and indexing
        // after `vec![…]` is code.
        assert!(clean("crash: ![frame][shot]"));
        assert!(clean("let first = vec![1, 2][0];"));
    }

    #[test]
    fn rejects_game_data_attachments_but_not_logs() {
        let file = |name: &str| format!("https://{FILES}9/{name}");
        assert!(!clean(&file("slot1.sav")));
        assert!(!clean(&file("build.zip")));
        assert!(!clean(&file("title.exe")));
        assert!(!clean(&format!("{}?download=1", file("title.exe"))));
        assert!(!clean(&format!("Repro: {}.", file("title.exe"))));
        assert!(!clean(&file("bundle.tar.gz")));
        assert!(!clean(&file("bundle.tgz")));
        assert!(clean(&file("metal.log")));
        assert!(clean(&file("test-metal.txt")));
    }

    #[test]
    fn rejects_sharing_links_and_torrents() {
        assert!(!clean("get it at https://mega.nz/file/abc"));
        assert!(!clean("https://www.mediafire.com/file/x"));
        assert!(!clean("magnet:?xt=urn:btih:abc"));
        assert!(!clean("https://example.org/a.torrent"));
        // A host name inside a path is not the host.
        assert!(clean("https://github.com/someone/mega.nz-notes"));
    }

    #[test]
    fn rejects_sharing_hosts_however_the_authority_is_written() {
        assert!(!clean("https://mega.nz:443/file/abc"));
        assert!(!clean("https://www.mediafire.com:443"));
        assert!(!clean("It is on https://mega.nz."));
        assert!(!clean("https://gofile.io?d=abc"));
        assert!(!clean("https://mega.nz#file"));
        assert!(!clean("https://user:pass@mega.nz/file/abc"));
        // A sharing host used as a user name is not where the link goes.
        assert!(clean("https://mega.nz@example.org/"));
        // Another host with a port, naming a sharing host only in its path.
        assert!(clean("https://example.org:443/mega.nz"));
    }

    #[test]
    fn rejects_audio_links() {
        // Built at run time so this file passes the repository's media check.
        for ext in ["mp3", "wav", "ogg", "flac", "m4a", "aac", "opus"] {
            let link = format!("https://example.org/track.{ext}");
            assert!(!clean(&link), "{link}");
        }
    }

    #[test]
    fn matches_reference_labels_with_collapsed_whitespace() {
        let url = format!("https://{ASSETS}abc");
        let image = |used: &str, defined: &str| {
            let problems = check(&format!("![frame][{used}]\n\n[{defined}]: {url}"), &[]);
            problems.iter().any(|p| p == "embeds an image or video")
        };
        assert!(image("my ref", "my   ref"));
        assert!(image("my \t ref", "my ref"));
        assert!(image("my ref", " my ref "));
        assert!(!image("my ref", "myref"));
    }

    #[test]
    fn rejects_executable_fingerprints_and_pasted_data() {
        let sha = "9f8".repeat(21) + "6";
        assert!(!clean(&format!("exe sha256 {sha}")));
        assert!(!clean(&"QUJD".repeat(200)));
    }
}
