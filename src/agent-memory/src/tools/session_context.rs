//! Session-Start context injection (A-7).
//!
//! Assembles historical context for a new session by combining:
//! 1. Recent session summaries (from `facts/summary/*.md`)
//! 2. High-confidence facts from other categories
//!
//! Designed to be called at session start (e.g. by copilot-shell's
//! `autoRecallHook`) so the agent begins with awareness of past work.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::os::fd::AsFd;
use std::path::Path;

use chrono::{DateTime, Utc};
use walkdir::WalkDir;

use super::memory_timestamp::{compare_created_at_descending, parse_created_at};
use crate::audit::AuditEntry;
use crate::error::Result;
use crate::safe_fs;
use crate::service::MemoryService;

const TOOL: &str = "memory_session_context";
const DEFAULT_LIMIT: usize = 5;
const HIGH_CONFIDENCE_THRESHOLD: f64 = 0.8;
const PREVIEW_BYTES: usize = 512;
const MAX_CONTEXT_BYTES: usize = 8192;

/// Build a session-start context string from recent session summaries and
/// high-confidence facts. Returns a markdown-formatted context suitable for
/// injection into the agent's system prompt.
///
/// - `limit`: max number of recent session summaries to include (default 5)
pub fn memory_session_context(svc: &MemoryService, limit: Option<usize>) -> Result<String> {
    let limit = limit.unwrap_or(DEFAULT_LIMIT).max(1);

    // Collect all fact files with their frontmatter metadata.
    let mut summaries: Vec<FactEntry> = Vec::new();
    let mut high_confidence: Vec<FactEntry> = Vec::new();

    let facts_dir = svc.mount.root.join("facts");
    for entry in WalkDir::new(&facts_dir).follow_links(false).into_iter() {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        // Compute mount-relative path
        let rel = match path.strip_prefix(&svc.mount.root) {
            Ok(r) => r.to_string_lossy().to_string(),
            Err(_) => continue,
        };
        if !rel.starts_with("facts/") {
            continue;
        }

        let content = match safe_fs::read_to_string(svc.mount.root_fd.as_fd(), Path::new(&rel)) {
            Ok(c) => c,
            Err(_) => continue,
        };

        let (fm, _body) = parse_frontmatter(&content);
        let category = fm.get("category").cloned().unwrap_or_default();
        let created_at = fm.get("created_at").cloned().unwrap_or_default();
        let title = fm
            .get("title")
            .cloned()
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| rel.clone());
        let confidence: f64 = fm
            .get("confidence")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0.0);
        let session_id = fm.get("session_id").cloned().unwrap_or_default();

        let fact = FactEntry {
            category,
            title,
            created_at_utc: parse_created_at(&created_at),
            created_at,
            confidence,
            session_id,
            path: rel,
            body: _body,
        };

        if fact.category == "summary" {
            summaries.push(fact);
        } else if fact.confidence >= HIGH_CONFIDENCE_THRESHOLD {
            high_confidence.push(fact);
        }
    }

    // Sort summaries by timestamp descending (most recent first).
    sort_summaries(&mut summaries);
    summaries.truncate(limit);

    // Sort high-confidence facts by confidence descending.
    sort_high_confidence(&mut high_confidence);
    high_confidence.truncate(limit);

    // Assemble context string.
    let mut out = String::new();
    let mut bytes_used = 0;

    if !summaries.is_empty() {
        out.push_str("# Recent Sessions\n\n");
        for s in &summaries {
            if bytes_used >= MAX_CONTEXT_BYTES {
                break;
            }
            let section = format!(
                "## {}\n_session: {} | created: {}_\n\n{}\n\n",
                s.title,
                s.session_id,
                s.created_at,
                take_preview(&s.body)
            );
            if bytes_used + section.len() > MAX_CONTEXT_BYTES {
                break;
            }
            out.push_str(&section);
            bytes_used += section.len();
        }
    }

    if !high_confidence.is_empty() {
        out.push_str("# Key Memories\n\n");
        for f in &high_confidence {
            if bytes_used >= MAX_CONTEXT_BYTES {
                break;
            }
            let section = format!(
                "## [{}] {}\n_confidence: {:.2} | created: {}_\n\n{}\n\n",
                f.category,
                f.title,
                f.confidence,
                f.created_at,
                take_preview(&f.body)
            );
            if bytes_used + section.len() > MAX_CONTEXT_BYTES {
                break;
            }
            out.push_str(&section);
            bytes_used += section.len();
        }
    }

    if out.is_empty() {
        out.push_str("(no historical context available yet)");
    }

    svc.audit_log(AuditEntry::new(TOOL).bytes(out.len() as u64));
    Ok(out)
}

struct FactEntry {
    category: String,
    title: String,
    created_at: String,
    /// Parsed `created_at`, so values carrying different UTC offsets compare
    /// by instant instead of by raw text.
    created_at_utc: Option<DateTime<Utc>>,
    confidence: f64,
    session_id: String,
    /// Mount-relative path, the last deterministic ordering key.
    path: String,
    body: String,
}

impl FactEntry {
    /// Key for the shared chronological comparator: parsed instant, then the
    /// raw frontmatter text, then the mount-relative path.
    fn order_key(&self) -> (&Option<DateTime<Utc>>, &str, &str) {
        (&self.created_at_utc, &self.created_at, &self.path)
    }
}

/// Order summaries newest-first by timestamp.
///
/// `created_at` is accepted in several shapes (RFC3339 with any offset,
/// offsetless, date-only), so the raw text is not an instant ordering. Reuse
/// the shared helper to stay consistent with the other memory tools, and keep
/// the text-then-path fallback so the result never depends on the order in
/// which the facts directory was traversed.
fn sort_summaries(entries: &mut [FactEntry]) {
    entries.sort_by(|a, b| compare_created_at_descending(a.order_key(), b.order_key()));
}

/// Order high-confidence facts by confidence descending.
///
/// Equal confidence is broken by the same deterministic key used for
/// summaries, so which facts survive the `limit` truncation is reproducible
/// instead of following the directory traversal order.
fn sort_high_confidence(entries: &mut [FactEntry]) {
    entries.sort_by(|a, b| {
        b.confidence
            .partial_cmp(&a.confidence)
            .unwrap_or(Ordering::Equal)
            .then_with(|| compare_created_at_descending(a.order_key(), b.order_key()))
    });
}

/// Parse YAML-like frontmatter from a markdown string.
/// Returns (frontmatter_map, body).
fn parse_frontmatter(content: &str) -> (HashMap<String, String>, String) {
    let mut fm = HashMap::new();
    if let Some(rest) = content.strip_prefix("---\n") {
        if let Some(end) = rest.find("\n---\n") {
            let fm_str = &rest[..end];
            let body = rest[end + 5..].to_string();
            for line in fm_str.lines() {
                if let Some(item) = line.strip_prefix("  - ") {
                    // List item — skip for flat parsing
                    let _ = item;
                    continue;
                }
                if let Some((key, value)) = line.split_once(": ") {
                    let value = unquote_yaml(value.trim());
                    fm.insert(key.trim().to_string(), value);
                } else if let Some(key) = line.strip_suffix(':') {
                    fm.insert(key.trim().to_string(), String::new());
                }
            }
            return (fm, body);
        }
    }
    (fm, content.to_string())
}

/// Strip YAML double-quotes from a frontmatter value.
fn unquote_yaml(s: &str) -> String {
    if s.starts_with('"') && s.ends_with('"') && s.len() >= 2 {
        s[1..s.len() - 1]
            .replace("\\\"", "\"")
            .replace("\\\\", "\\")
    } else {
        s.to_string()
    }
}

/// Take a preview of the body, capped at PREVIEW_BYTES (char-boundary safe).
fn take_preview(s: &str) -> String {
    if s.len() <= PREVIEW_BYTES {
        return s.trim().to_string();
    }
    let mut idx = PREVIEW_BYTES;
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    let mut out = s[..idx].trim().to_string();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `FactEntry` for ordering tests; only the ordering keys matter.
    fn fact(title: &str, created_at: &str, confidence: f64, path: &str) -> FactEntry {
        FactEntry {
            category: "decision".to_string(),
            title: title.to_string(),
            created_at: created_at.to_string(),
            created_at_utc: parse_created_at(created_at),
            confidence,
            session_id: String::new(),
            path: path.to_string(),
            body: String::new(),
        }
    }

    fn titles(entries: &[FactEntry]) -> Vec<&str> {
        entries.iter().map(|entry| entry.title.as_str()).collect()
    }

    #[test]
    fn sort_summaries_orders_by_instant_not_by_raw_text() {
        let mut entries = vec![
            fact("Undated", "", 0.9, "facts/summary/undated.md"),
            fact(
                "Oldest",
                "2026-12-06T09:00:00Z",
                0.9,
                "facts/summary/oldest.md",
            ),
            // 14:55 UTC: raw text sorts last, instant sorts second.
            fact(
                "Middle",
                "2026-12-06T23:55:00+09:00",
                0.9,
                "facts/summary/middle.md",
            ),
            // 2026-12-06T15:30 UTC: newest instant, raw text sorts first.
            fact(
                "Newest",
                "2026-12-07T00:30:00+09:00",
                0.9,
                "facts/summary/newest.md",
            ),
        ];

        sort_summaries(&mut entries);

        assert_eq!(titles(&entries), ["Newest", "Middle", "Oldest", "Undated"]);
    }

    #[test]
    fn sort_summaries_result_does_not_depend_on_input_order() {
        // Every rotation of the same entries must converge on one order, which
        // is what makes the truncation after the sort reproducible.
        let table = [
            ("Undated", "", "facts/summary/undated.md"),
            ("Oldest", "2026-12-06T09:00:00Z", "facts/summary/oldest.md"),
            (
                "Middle",
                "2026-12-06T23:55:00+09:00",
                "facts/summary/middle.md",
            ),
            (
                "Newest",
                "2026-12-07T00:30:00+09:00",
                "facts/summary/newest.md",
            ),
        ];
        let expected = ["Newest", "Middle", "Oldest", "Undated"];

        for rotation in 0..table.len() {
            let mut entries: Vec<FactEntry> = table
                .iter()
                .cycle()
                .skip(rotation)
                .take(table.len())
                .map(|(title, created_at, path)| fact(title, created_at, 0.9, path))
                .collect();

            sort_summaries(&mut entries);

            assert_eq!(titles(&entries), expected, "rotation {rotation}");
        }
    }

    #[test]
    fn sort_high_confidence_keeps_confidence_rank_and_breaks_ties_by_key() {
        let mut entries = vec![
            fact(
                "Tie alpha",
                "2026-12-06T14:00:00Z",
                0.95,
                "facts/decision/alpha.md",
            ),
            fact(
                "Lowest",
                "2026-12-06T18:00:00Z",
                0.81,
                "facts/decision/low.md",
            ),
            fact(
                "Tie zebra",
                "2026-12-06T15:00:00Z",
                0.95,
                "facts/decision/zebra.md",
            ),
            fact("Top", "2026-12-06T10:00:00Z", 0.99, "facts/decision/top.md"),
        ];

        sort_high_confidence(&mut entries);

        assert_eq!(
            titles(&entries),
            ["Top", "Tie zebra", "Tie alpha", "Lowest"],
            "confidence must outrank the tie-break, and equal confidence must sort newest-first"
        );
    }

    #[test]
    fn sort_high_confidence_falls_back_to_path_when_confidence_and_time_match() {
        let mut entries = vec![
            fact(
                "Second path",
                "2026-12-06T15:00:00Z",
                0.9,
                "facts/decision/second.md",
            ),
            fact(
                "First path",
                "2026-12-06T15:00:00Z",
                0.9,
                "facts/decision/first.md",
            ),
        ];

        sort_high_confidence(&mut entries);

        assert_eq!(titles(&entries), ["First path", "Second path"]);
    }

    #[test]
    fn sort_high_confidence_result_does_not_depend_on_input_order() {
        let table = [
            ("Tie b", "2026-12-06T15:00:00Z", 0.9, "facts/decision/b.md"),
            (
                "Higher",
                "2026-12-06T09:00:00Z",
                0.95,
                "facts/decision/c.md",
            ),
            ("Tie a", "2026-12-06T15:00:00Z", 0.9, "facts/decision/a.md"),
        ];
        let expected = ["Higher", "Tie a", "Tie b"];

        for rotation in 0..table.len() {
            let mut entries: Vec<FactEntry> = table
                .iter()
                .cycle()
                .skip(rotation)
                .take(table.len())
                .map(|(title, created_at, confidence, path)| {
                    fact(title, created_at, *confidence, path)
                })
                .collect();

            sort_high_confidence(&mut entries);

            assert_eq!(titles(&entries), expected, "rotation {rotation}");
        }
    }

    /// A service rooted in a throwaway store, mirroring the other file-tool tests.
    fn setup() -> (tempfile::TempDir, MemoryService) {
        let tmp = tempfile::tempdir().unwrap();
        let mut config = crate::config::AppConfig::default();
        config.memory.paths.base_dir = tmp.path().to_string_lossy().to_string();
        config.memory.index.enabled = false;
        config.memory.git.enabled = false;
        config.memory.mount.strategy = crate::mount::MountStrategyKind::Userland;
        config.memory.session.base_dir = tmp.path().join("sessions").to_string_lossy().to_string();
        let svc = MemoryService::new(config).unwrap();
        (tmp, svc)
    }

    /// Write one fact file under the mount root.
    fn write_fact(
        svc: &MemoryService,
        rel: &str,
        category: &str,
        title: &str,
        created_at: &str,
        confidence: &str,
    ) {
        let path = svc.mount.root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            format!(
                "---\ncategory: {category}\ntitle: \"{title}\"\nsession_id: {title}\n\
                 created_at: {created_at}\nconfidence: {confidence}\n---\n\nBody of {title}.\n"
            ),
        )
        .unwrap();
    }

    /// `##` titles emitted under `heading`, in output order.
    fn titles_under(out: &str, heading: &str) -> Vec<String> {
        let mut titles = Vec::new();
        let mut in_section = false;
        for line in out.lines() {
            if let Some(name) = line.strip_prefix("# ") {
                in_section = name == heading.trim_start_matches("# ");
                continue;
            }
            if in_section {
                if let Some(title) = line.strip_prefix("## ") {
                    titles.push(title.to_string());
                }
            }
        }
        titles
    }

    #[test]
    fn session_context_orders_summaries_by_instant_across_utc_offsets() {
        let (_tmp, svc) = setup();
        // 23:55 at +09:00 is 14:55 UTC, i.e. older than 15:00Z even though its
        // raw text sorts after it.
        write_fact(
            &svc,
            "facts/summary/a.md",
            "summary",
            "Older plus-nine session",
            "2026-12-06T23:55:00+09:00",
            "0.9",
        );
        write_fact(
            &svc,
            "facts/summary/b.md",
            "summary",
            "Newer utc session",
            "2026-12-06T15:00:00Z",
            "0.9",
        );

        let out = memory_session_context(&svc, None).unwrap();
        assert_eq!(
            titles_under(&out, "# Recent Sessions"),
            ["Newer utc session", "Older plus-nine session"],
            "context was:\n{out}"
        );
    }

    #[test]
    fn session_context_limit_keeps_the_newest_summaries_across_offsets() {
        let (_tmp, svc) = setup();
        // 14:55 UTC, 15:00 UTC and 09:00 UTC: the raw-text order drops the
        // newest summary and recalls the oldest one once `limit` truncates.
        write_fact(
            &svc,
            "facts/summary/a.md",
            "summary",
            "Middle plus-nine",
            "2026-12-06T23:55:00+09:00",
            "0.9",
        );
        write_fact(
            &svc,
            "facts/summary/b.md",
            "summary",
            "Newest utc",
            "2026-12-06T15:00:00Z",
            "0.9",
        );
        write_fact(
            &svc,
            "facts/summary/d.md",
            "summary",
            "Oldest plus-eleven",
            "2026-12-06T20:00:00+11:00",
            "0.9",
        );

        let out = memory_session_context(&svc, Some(2)).unwrap();
        assert_eq!(
            titles_under(&out, "# Recent Sessions"),
            ["Newest utc", "Middle plus-nine"],
            "context was:\n{out}"
        );
    }

    #[test]
    fn session_context_orders_equal_confidence_facts_by_a_deterministic_key() {
        let (_tmp, svc) = setup();
        write_fact(
            &svc,
            "facts/decision/alpha.md",
            "decision",
            "Alpha fact",
            "2026-12-06T14:00:00Z",
            "0.9",
        );
        write_fact(
            &svc,
            "facts/decision/middle.md",
            "decision",
            "Middle fact",
            "2026-12-06T16:00:00Z",
            "0.9",
        );
        write_fact(
            &svc,
            "facts/decision/zebra.md",
            "decision",
            "Zebra fact",
            "2026-12-06T15:00:00Z",
            "0.9",
        );

        let out = memory_session_context(&svc, None).unwrap();
        assert_eq!(
            titles_under(&out, "# Key Memories"),
            [
                "[decision] Middle fact",
                "[decision] Zebra fact",
                "[decision] Alpha fact"
            ],
            "context was:\n{out}"
        );
    }

    #[test]
    fn session_context_breaks_identical_timestamp_ties_by_path() {
        let (_tmp, svc) = setup();
        write_fact(
            &svc,
            "facts/decision/second.md",
            "decision",
            "Second path",
            "2026-12-06T15:00:00Z",
            "0.9",
        );
        write_fact(
            &svc,
            "facts/decision/first.md",
            "decision",
            "First path",
            "2026-12-06T15:00:00Z",
            "0.9",
        );

        let out = memory_session_context(&svc, None).unwrap();
        assert_eq!(
            titles_under(&out, "# Key Memories"),
            ["[decision] First path", "[decision] Second path"],
            "context was:\n{out}"
        );
    }

    #[test]
    fn parse_frontmatter_extracts_fields() {
        let content = "---\nid: 01J\nsession_id: ses-1\ncategory: summary\ntitle: \"Test session\"\ncreated_at: 2026-06-25T10:00:00Z\nconfidence: 0.9\n---\n\nSession body text here.";
        let (fm, body) = parse_frontmatter(content);
        assert_eq!(fm.get("category").unwrap(), "summary");
        assert_eq!(fm.get("title").unwrap(), "Test session");
        assert_eq!(fm.get("session_id").unwrap(), "ses-1");
        assert!(body.contains("Session body text"));
    }

    #[test]
    fn parse_frontmatter_no_frontmatter() {
        let content = "Just a body without frontmatter.";
        let (fm, body) = parse_frontmatter(content);
        assert!(fm.is_empty());
        assert_eq!(body, content);
    }

    #[test]
    fn take_preview_truncates_safely() {
        let long = "a".repeat(1000);
        let preview = take_preview(&long);
        assert!(preview.len() <= PREVIEW_BYTES + 10); // +10 for ellipsis
        assert!(preview.ends_with('…'));
    }

    #[test]
    fn take_preview_short_unchanged() {
        let short = "short text";
        assert_eq!(take_preview(short), short);
    }
}
