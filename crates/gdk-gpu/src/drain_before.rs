//! mac: `MACBOX_DRAIN_BEFORE=<hash prefix>[,<hash prefix>...][:cut|:wait][:max=N]`
//! (unset or empty: nothing changes) and `MACBOX_DRAIN_BEFORE_LOG=1` (log only).
//!
//! When a command list records an indirect dispatch of a compute program whose
//! shader hash starts with one of the configured prefixes, it emits a
//! [`crate::metal::Stream::drain`] command right before that dispatch. The
//! Metal bridge ends active encoders, commits the command buffer with
//! `MTLSharedEvent` GPU-side ordering, and encodes the dispatch and following
//! commands in a fresh command buffer. `:cut` (the default) continues without
//! blocking the CPU; `:wait` also blocks until the committed command buffer
//! finishes on the GPU. Optional `:max=N` caps how many matching drains are
//! emitted per frame (reset on present) to avoid excessive splits in scenes
//! where a cull shader dispatches many times per frame.
//!
//! Hashes are the 16-digit prefixes logged by `shader translated` (BLAKE3 of the
//! shader container). Which program to name is title-specific, so no hash ships
//! with this repository.
//!
//! `MACBOX_DRAIN_BEFORE_LOG=1` (log only) reports per-window indirect compute
//! dispatch counts by shader hash so a user can identify candidate programs.
//! A separate list highlights dispatches that use a count buffer, including
//! ones hidden by the limits on the frequency lists.

#![cfg_attr(not(windows), allow(dead_code))]

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

const NAME: &str = "MACBOX_DRAIN_BEFORE";
const LOG_NAME: &str = "MACBOX_DRAIN_BEFORE_LOG";

/// Identification line: programs at this many dispatches per frame or fewer are
/// all listed (up to [`FEW_LISTED`]); of the others, the [`TOP`] most dispatched.
const FEW: f64 = 4.0;
const FEW_LISTED: usize = 32;
const TOP: usize = 8;
const COUNTED_LISTED: usize = 32;

/// Parsed `MACBOX_DRAIN_BEFORE` rule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Rule {
    /// Lower-case hex prefixes of shader hashes (4..=16 hex digits).
    prefixes: Vec<String>,
    /// `:wait`: also wait on CPU for the committed command buffer.
    wait: bool,
    /// Optional `:max=N`: maximum matching drains emitted per frame (0 = unlimited).
    max_per_frame: u64,
}

impl Rule {
    /// Whether any of `hashes` starts with one of the prefixes.
    fn matches<'a>(&self, hashes: impl IntoIterator<Item = &'a str>) -> bool {
        hashes.into_iter().any(|h| self.prefixes.iter().any(|p| h.starts_with(p.as_str())))
    }
}

/// Parses `value` into `(Option<Rule>, invalid_tokens)`.
///
/// Format: `<4-16 hex digits>[,...][:cut|:wait][:max=N]` (trailing modifiers
/// may appear in any order). An unknown modifier turns the switch off rather
/// than guessing.
fn parse(value: &str) -> (Option<Rule>, Vec<String>) {
    let value = value.trim();
    if value.is_empty() {
        return (None, Vec::new());
    }
    let mut parts = value.split(':');
    let list = parts.next().unwrap_or("");
    let mut wait = false;
    let mut max_per_frame = 0u64;
    for raw_mod in parts {
        let m = raw_mod.trim().to_ascii_lowercase();
        if m.is_empty() || m == "cut" {
            wait = false;
        } else if m == "wait" {
            wait = true;
        } else if let Some(n_str) = m.strip_prefix("max=") {
            match n_str.parse::<u64>() {
                Ok(n) if n > 0 => max_per_frame = n,
                _ => return (None, vec![format!(":{raw_mod}")]),
            }
        } else {
            return (None, vec![format!(":{raw_mod}")]);
        }
    }
    let mut bad = Vec::new();
    let mut prefixes: Vec<String> = Vec::new();
    for entry in list.split(',').map(str::trim).filter(|e| !e.is_empty()) {
        if (4..=16).contains(&entry.len()) && entry.bytes().all(|b| b.is_ascii_hexdigit()) {
            let p = entry.to_ascii_lowercase();
            if !prefixes.contains(&p) {
                prefixes.push(p);
            }
        } else {
            bad.push(entry.to_owned());
        }
    }
    ((!prefixes.is_empty()).then_some(Rule { prefixes, wait, max_per_frame }), bad)
}

/// The active rule, read once from the environment.
fn rule() -> Option<&'static Rule> {
    static RULE: OnceLock<Option<Rule>> = OnceLock::new();
    RULE.get_or_init(|| {
        let value = std::env::var(NAME).unwrap_or_default();
        let (rule, bad) = parse(&value);
        if !bad.is_empty() {
            tracing::warn!(
                left_out = ?bad,
                "{NAME} expects <4-16 hex digits>[,...][:cut|:wait][:max=N]; these were left out"
            );
        }
        if let Some(r) = &rule {
            tracing::info!(
                programs = %r.prefixes.join(","),
                mode = if r.wait { "wait" } else { "cut" },
                max_per_frame = r.max_per_frame,
                "{NAME}: committing the command buffer before indirect dispatches of matching compute programs"
            );
        }
        rule
    })
    .as_ref()
}

/// Whether `MACBOX_DRAIN_BEFORE_LOG=1` is enabled (cached).
pub(crate) fn logging() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = crate::switch::on(LOG_NAME);
        if on {
            tracing::info!("{LOG_NAME}=1: logging indirect compute dispatches by shader hash each summary window");
        }
        on
    })
}

/// Per-frame counter for `:max=N` capping.
static FRAME_ASKED: AtomicU64 = AtomicU64::new(0);
static FRAME_CAPPED: AtomicU64 = AtomicU64::new(0);

/// Window counters for the `metal frame summary` line.
static ASKED: AtomicU64 = AtomicU64::new(0);
static DONE: AtomicU64 = AtomicU64::new(0);
static EMPTY: AtomicU64 = AtomicU64::new(0);
static NS: AtomicU64 = AtomicU64::new(0);

/// Resets the per-frame drain cap counter on present.
pub(crate) fn on_present() {
    FRAME_ASKED.store(0, Ordering::Relaxed);
}

/// Returns `Some(wait)` when a drain command should precede an indirect compute
/// dispatch whose pipeline has `hashes`. Fast path when unset: one cached load.
pub(crate) fn before<'a, I: IntoIterator<Item = &'a str>>(hashes: impl FnOnce() -> I) -> Option<bool> {
    let rule = rule()?;
    if !rule.matches(hashes()) {
        return None;
    }
    if rule.max_per_frame > 0 {
        let prev = FRAME_ASKED.fetch_add(1, Ordering::Relaxed);
        if prev >= rule.max_per_frame {
            FRAME_CAPPED.fetch_add(1, Ordering::Relaxed);
            return None;
        }
    }
    ASKED.fetch_add(1, Ordering::Relaxed);
    Some(rule.wait)
}

/// Records the bridge's drain counts from one submission.
pub(crate) fn note_bridge(drains: u64, empty: u64, ns: u64) {
    DONE.fetch_add(drains, Ordering::Relaxed);
    EMPTY.fetch_add(empty, Ordering::Relaxed);
    NS.fetch_add(ns, Ordering::Relaxed);
}

/// Summary field `drain=[...]` over `frames`, resetting window counters; `None`
/// when `MACBOX_DRAIN_BEFORE` is unset.
pub(crate) fn window_text(frames: f64) -> Option<String> {
    let rule = rule()?;
    let frames = frames.max(1.0);
    let asked = ASKED.swap(0, Ordering::Relaxed);
    let done = DONE.swap(0, Ordering::Relaxed);
    let empty = EMPTY.swap(0, Ordering::Relaxed);
    let ns = NS.swap(0, Ordering::Relaxed);
    let capped = FRAME_CAPPED.swap(0, Ordering::Relaxed);
    Some(text(rule, frames, asked, done, empty, ns, capped))
}

fn text(rule: &Rule, frames: f64, asked: u64, done: u64, empty: u64, ns: u64, capped: u64) -> String {
    let mut s = format!(
        "[on hashes={} n={:.1} {} ms={:.2} empty={:.1}",
        rule.prefixes.join(","),
        done as f64 / frames,
        if rule.wait { "wait" } else { "cut" },
        ns as f64 / 1e6 / frames,
        empty as f64 / frames,
    );
    if rule.max_per_frame > 0 {
        s.push_str(&format!(" max={} capped={:.1}", rule.max_per_frame, capped as f64 / frames));
    }
    if asked != done {
        s.push_str(&format!(" recorded={:.1}", asked as f64 / frames));
    }
    s.push(']');
    s
}

/// Indirect compute dispatches by program since the last window (`MACBOX_DRAIN_BEFORE_LOG=1`).
static SEEN: Mutex<Option<HashMap<String, [u64; 2]>>> = Mutex::new(None);

/// Notes one indirect compute dispatch when `MACBOX_DRAIN_BEFORE_LOG=1`.
pub(crate) fn note_indirect<'a>(hashes: impl IntoIterator<Item = &'a str>, counted: bool) {
    let key = hashes.into_iter().collect::<Vec<_>>().join("+");
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    let n = seen.get_or_insert_with(HashMap::new).entry(key).or_default();
    n[0] += 1;
    n[1] += u64::from(counted);
}

/// Emits the identification line over `frames` frames (no-op when logging is off).
pub(crate) fn log(frames: f64) {
    if !logging() {
        return;
    }
    let seen = SEEN.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or_default();
    tracing::info!("{}", log_line(&seen, frames));
}

fn log_line(seen: &HashMap<String, [u64; 2]>, frames: f64) -> String {
    let frames = frames.max(1.0);
    let total: u64 = seen.values().map(|[n, _]| n).sum();
    let mut by: Vec<(&String, &[u64; 2])> = seen.iter().collect();
    by.sort_unstable_by(|a, b| b.1[0].cmp(&a.1[0]).then_with(|| a.0.cmp(b.0)));
    let entry = |(h, [n, c]): &(&String, &[u64; 2])| {
        format!("{h} {:.1} (counted {:.1})", *n as f64 / frames, *c as f64 / frames)
    };
    let (few, most): (Vec<_>, Vec<_>) = by.iter().partition(|(_, [n, _])| *n as f64 / frames <= FEW);
    let mut few_text = few.iter().take(FEW_LISTED).map(entry).collect::<Vec<_>>().join(", ");
    if few.len() > FEW_LISTED {
        few_text.push_str(&format!(", +{} more", few.len() - FEW_LISTED));
    }
    let mut most_text = most.iter().take(TOP).map(entry).collect::<Vec<_>>().join(", ");
    if most.len() > TOP {
        most_text.push_str(&format!(", +{} more", most.len() - TOP));
    }
    let mut line = format!(
        "{LOG_NAME}: {:.1} indirect compute dispatches/frame from {} programs; at most {FEW} per frame: [{few_text}]; most dispatched: [{most_text}]",
        total as f64 / frames,
        seen.len()
    );
    let mut counted: Vec<_> = seen.iter().filter(|(_, counts)| counts[1] > 0).collect();
    counted.sort_unstable_by(|a, b| a.1[0].cmp(&b.1[0]).then_with(|| a.0.cmp(b.0)));
    if !counted.is_empty() {
        let mut counted_text = counted
            .iter()
            .take(COUNTED_LISTED)
            .map(|(h, [n, c])| format!("{h} {:.1}/frame (counted_total={c})", *n as f64 / frames))
            .collect::<Vec<_>>()
            .join(", ");
        if counted.len() > COUNTED_LISTED {
            counted_text.push_str(&format!(", +{} more", counted.len() - COUNTED_LISTED));
        }
        line.push_str(&format!("; count-buffer programs: [{counted_text}]"));
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(prefixes: &[&str], wait: bool, max_per_frame: u64) -> Option<Rule> {
        Some(Rule { prefixes: prefixes.iter().map(|p| (*p).to_owned()).collect(), wait, max_per_frame })
    }

    #[test]
    fn unset_or_empty_is_off() {
        assert_eq!(parse(""), (None, vec![]));
        assert_eq!(parse("  "), (None, vec![]));
        assert_eq!(parse(":cut"), (None, vec![]));
        assert_eq!(parse(","), (None, vec![]));
    }

    #[test]
    fn cut_is_default_and_wait_and_max_parse() {
        assert_eq!(parse("0123abcd"), (rule(&["0123abcd"], false, 0), vec![]));
        assert_eq!(parse("0123abcd:cut"), (rule(&["0123abcd"], false, 0), vec![]));
        assert_eq!(parse("0123abcd:wait"), (rule(&["0123abcd"], true, 0), vec![]));
        assert_eq!(parse(" 0123ABCD : WAIT "), (rule(&["0123abcd"], true, 0), vec![]));
        assert_eq!(parse("0123abcd:cut:max=2"), (rule(&["0123abcd"], false, 2), vec![]));
        assert_eq!(parse("0123abcd:max=3:wait"), (rule(&["0123abcd"], true, 3), vec![]));
        assert_eq!(parse("0123abcd:max=0"), (None, vec![":max=0".to_owned()]));
    }

    #[test]
    fn several_prefixes_and_full_hashes() {
        assert_eq!(
            parse("0123abcd, 0123456789ABCDEF,89abcdef,0123abcd:cut"),
            (rule(&["0123abcd", "0123456789abcdef", "89abcdef"], false, 0), vec![])
        );
    }

    #[test]
    fn bad_entries_and_bad_mode() {
        assert_eq!(parse("012,0123abcd"), (rule(&["0123abcd"], false, 0), vec!["012".to_owned()]));
        assert_eq!(
            parse("xyz12345,0123456789abcdef01"),
            (None, vec!["xyz12345".to_owned(), "0123456789abcdef01".to_owned()])
        );
        assert_eq!(parse("0123abcd:sometimes"), (None, vec![":sometimes".to_owned()]));
    }

    #[test]
    fn prefixes_match_shader_hashes() {
        let r = parse("01234567,fedc").0.unwrap();
        assert!(r.matches(["0123456789abcdef"]));
        assert!(r.matches(["0011223344556677", "fedcba9876543210"]));
        assert!(!r.matches(["8899aabbccddeeff"]));
        assert!(!r.matches(["00123456"]));
        assert!(!r.matches(std::iter::empty::<&str>()));
    }

    #[test]
    fn frame_summary_text_formats_cleanly() {
        let r = parse("0123abcd").0.unwrap();
        assert_eq!(text(&r, 2.0, 6, 6, 2, 3_000_000, 0), "[on hashes=0123abcd n=3.0 cut ms=1.50 empty=1.0]");
        let r = parse("0123abcd:cut:max=2").0.unwrap();
        assert_eq!(
            text(&r, 2.0, 4, 4, 0, 200_000, 10),
            "[on hashes=0123abcd n=2.0 cut ms=0.10 empty=0.0 max=2 capped=5.0]"
        );
    }

    #[test]
    fn identification_line_splits_few_and_most() {
        let mut seen = HashMap::new();
        seen.insert("8899aabbccddeeff".to_owned(), [10, 0]);
        seen.insert("0123456789abcdef".to_owned(), [40, 40]);
        seen.insert("fedcba9876543210".to_owned(), [900, 0]);
        let line = log_line(&seen, 10.0);
        assert!(
            line.contains("95.0 indirect compute dispatches/frame from 3 programs"),
            "{line}"
        );
        assert!(
            line.contains(
                "at most 4 per frame: [0123456789abcdef 4.0 (counted 4.0), 8899aabbccddeeff 1.0 (counted 0.0)]; \
                 most dispatched: [fedcba9876543210 90.0 (counted 0.0)]"
            ),
            "{line}"
        );
        assert!(
            line.ends_with(
                "; count-buffer programs: [0123456789abcdef 4.0/frame (counted_total=40)]"
            ),
            "{line}"
        );
    }

    #[test]
    fn count_buffer_list_finds_hidden_and_rare_programs() {
        let mut seen = HashMap::new();
        for i in 0..40 {
            seen.insert(format!("few{i:04}"), [3000, 0]);
            seen.insert(format!("many{i:04}"), [9000, 0]);
        }
        seen.insert("rare".to_owned(), [1, 1]);
        seen.insert("frequent".to_owned(), [5000, 1]);
        let line = log_line(&seen, 1000.0);
        let counted = line.split("; count-buffer programs: ").nth(1).unwrap();
        assert_eq!(
            counted,
            "[rare 0.0/frame (counted_total=1), frequent 5.0/frame (counted_total=1)]"
        );
        let regular = line.split("; count-buffer programs: ").next().unwrap();
        assert!(
            !regular.contains("rare") && !regular.contains("frequent"),
            "{regular}"
        );
    }

    #[test]
    fn count_buffer_list_is_bounded_and_deterministic() {
        let seen: HashMap<_, _> = (0..35)
            .rev()
            .map(|i| (format!("program{i:02}"), [1, 1]))
            .collect();
        let line = log_line(&seen, 1000.0);
        let counted = line.split("; count-buffer programs: ").nth(1).unwrap();
        assert!(
            counted.starts_with("[program00 0.0/frame (counted_total=1)"),
            "{counted}"
        );
        assert!(counted.contains("program31 "));
        assert!(!counted.contains("program32 "));
        assert!(counted.ends_with(", +3 more]"), "{counted}");
    }

    #[test]
    fn identification_line_without_count_buffers_is_unchanged() {
        let seen = HashMap::from([("program".to_owned(), [1, 0])]);
        assert_eq!(log_line(&seen, 1.0),
            "MACBOX_DRAIN_BEFORE_LOG: 1.0 indirect compute dispatches/frame from 1 programs; at most 4 per frame: [program 1.0 (counted 0.0)]; most dispatched: []");
    }
}
