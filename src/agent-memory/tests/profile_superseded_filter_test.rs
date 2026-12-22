//! Regression for GH-14714: retired memories must not reach the user profile.
//!
//! `mem_dream` synthesized the profile straight from the markdown under
//! `facts/` and `notes/observed/`, and neither reader looked at the
//! `superseded_by` key that the supersession path writes into a file's
//! frontmatter. A decision that had already been replaced therefore kept
//! contributing to the profile — in the JSON response and in the
//! `.anolisa/user-profile.toml` written next to it — and every retired entry
//! took one of the 20 slots each dimension is truncated to.
//!
//! These tests drive the two production entry points the report used:
//! `mem_write` for the store and `synthesize_profile` for the dream step. Both
//! readers are plain filesystem traversals, so the report's scenario runs once
//! with the BM25 index worker off and once with it on: `MEMORY_INDEX_ENABLED`
//! must not decide which memories are retired.

use std::collections::BTreeSet;

use tempfile::{TempDir, tempdir};

use agent_memory::config::AppConfig;
use agent_memory::service::MemoryService;
use agent_memory::tools::user_profile::{ProfileEntry, UserProfile, synthesize_profile};
use agent_memory::tools::write::write;

/// The report's four files, extended with one retired and one current entry for
/// the other two dimensions: `category: lesson` and `hint: preference` feed
/// `preferences`, `category: interest` and an unhinted note feed `context`.
const SEEDED: &[(&str, &str)] = &[
    (
        "facts/promoted/old.md",
        "---\ncategory: promoted\nsuperseded_by: new\n---\nUse release channel alpha.\n",
    ),
    (
        "facts/promoted/new.md",
        "---\ncategory: promoted\n---\nUse release channel stable.\n",
    ),
    (
        "notes/observed/past.md",
        "---\nhint: decision\nsuperseded_by: new\n---\nSign off on alpha.\n",
    ),
    (
        "notes/observed/now.md",
        "---\nhint: decision\n---\nSign off on stable.\n",
    ),
    (
        "facts/lessons/old.md",
        "---\ncategory: lesson\nsuperseded_by: new\n---\nRetry the alpha handshake.\n",
    ),
    (
        "facts/lessons/new.md",
        "---\ncategory: lesson\n---\nRetry the stable handshake.\n",
    ),
    (
        "facts/interests/old.md",
        "---\ncategory: interest\nsuperseded_by: new\n---\nAlpha rollout plan.\n",
    ),
    (
        "facts/interests/new.md",
        "---\ncategory: interest\n---\nStable rollout plan.\n",
    ),
    (
        "notes/observed/style-past.md",
        "---\nhint: preference\nsuperseded_by: new\n---\nPrefer alpha flags.\n",
    ),
    (
        "notes/observed/style-now.md",
        "---\nhint: preference\n---\nPrefer stable flags.\n",
    ),
    (
        "notes/observed/topic-past.md",
        "---\nsuperseded_by: new\n---\nAlpha migration notes.\n",
    ),
    (
        "notes/observed/topic-now.md",
        "---\nid: topic-now\n---\nStable migration notes.\n",
    ),
];

fn setup_service(index_enabled: bool) -> (TempDir, TempDir, MemoryService) {
    let store_tmp = tempdir().unwrap();
    let session_tmp = tempdir().unwrap();
    let mut cfg = AppConfig::default();
    cfg.global.user_id = "alice".into();
    cfg.memory.paths.base_dir = store_tmp.path().to_string_lossy().into();
    cfg.memory.session.base_dir = session_tmp.path().to_string_lossy().into();
    cfg.memory.mount.strategy = agent_memory::mount::MountStrategyKind::Userland;
    // The index worker is the variable under test. Everything else stays out of
    // the way: no git auto-commit, and no consolidation writing facts the
    // profile would then pick up as if they were seeded memories.
    cfg.memory.index.enabled = index_enabled;
    cfg.memory.git.enabled = false;
    cfg.memory.consolidation.enabled = false;
    cfg.memory.consolidation.incremental_interval = 0;
    let svc = MemoryService::new(cfg).unwrap();
    assert_eq!(
        svc.index.is_some(),
        index_enabled,
        "MEMORY_INDEX_ENABLED={index_enabled} must reach the service"
    );
    (store_tmp, session_tmp, svc)
}

fn seed(svc: &MemoryService) {
    for (path, content) in SEEDED {
        write(svc, path, content, false).unwrap_or_else(|e| panic!("mem_write {path}: {e}"));
    }
}

fn descriptions(entries: &[ProfileEntry]) -> BTreeSet<String> {
    entries.iter().map(|e| e.description.clone()).collect()
}

/// Descriptions synthesized from markdown, i.e. without the usage patterns
/// `analyze_session_logs` derives from the session log: seeding writes one row
/// per `mem_write`, and twelve rows for the same tool become a single
/// "frequently uses mem_write (12 times)" preference about the seeding itself.
fn from_markdown(entries: &[ProfileEntry]) -> BTreeSet<String> {
    descriptions(entries)
        .into_iter()
        .filter(|d| !d.starts_with("frequently uses "))
        .collect()
}

fn expected(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| (*s).to_string()).collect()
}

/// The profile `synthesize_profile` wrote to `.anolisa/user-profile.toml`.
fn saved_profile(svc: &MemoryService) -> UserProfile {
    let path = svc.mount.meta_dir.join("user-profile.toml");
    let content =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    toml::from_str(&content).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()))
}

/// Bytes of every seeded file, to show synthesis reads them and never rewrites
/// or deletes the memory it decided to drop.
fn source_bytes(svc: &MemoryService) -> Vec<(&'static str, Vec<u8>)> {
    SEEDED
        .iter()
        .map(|(path, _)| {
            let full = svc.mount.root.join(path);
            let bytes =
                std::fs::read(&full).unwrap_or_else(|e| panic!("read {}: {e}", full.display()));
            (*path, bytes)
        })
        .collect()
}

#[test]
fn superseded_facts_and_notes_stay_out_of_the_profile() {
    for index_enabled in [false, true] {
        let label = format!("MEMORY_INDEX_ENABLED={index_enabled}");
        let (_store, _sessions, svc) = setup_service(index_enabled);
        seed(&svc);
        let before = source_bytes(&svc);

        let profile = synthesize_profile(&svc).unwrap();

        // The report's own expectation: only the two stable decisions.
        assert_eq!(
            from_markdown(&profile.constraints),
            expected(&["Use release channel stable.", "Sign off on stable."]),
            "{label}: a decision named in `superseded_by` is not a current constraint"
        );
        // The other two dimensions route retired entries the same way.
        assert_eq!(
            from_markdown(&profile.preferences),
            expected(&["Retry the stable handshake.", "Prefer stable flags."]),
            "{label}: retired lessons and preferences must drop out too"
        );
        assert_eq!(
            from_markdown(&profile.context),
            expected(&["Stable rollout plan.", "Stable migration notes."]),
            "{label}: retired interests and observations must drop out too"
        );

        // What the dream step persisted has to agree with what it returned.
        let saved = saved_profile(&svc);
        assert_eq!(
            from_markdown(&saved.constraints),
            from_markdown(&profile.constraints),
            "{label}: .anolisa/user-profile.toml must not keep the retired decisions"
        );
        assert_eq!(
            from_markdown(&saved.preferences),
            from_markdown(&profile.preferences),
            "{label}: .anolisa/user-profile.toml must not keep the retired preferences"
        );
        assert_eq!(
            from_markdown(&saved.context),
            from_markdown(&profile.context),
            "{label}: .anolisa/user-profile.toml must not keep the retired context"
        );

        // Filtering happens in the readers, so the sources stay as written.
        assert_eq!(
            source_bytes(&svc),
            before,
            "{label}: synthesizing a profile must leave every source file intact"
        );
    }
}

#[test]
fn a_superseded_by_mention_in_the_body_stays_ordinary_text() {
    let (_store, _sessions, svc) = setup_service(false);
    let path = "notes/observed/current.md";
    let body =
        "The retired note carried superseded_by: 01HOLD in its frontmatter; this one is current.";
    write(
        &svc,
        path,
        &format!("---\nhint: decision\n---\n{body}\n"),
        false,
    )
    .unwrap();

    let profile = synthesize_profile(&svc).unwrap();

    assert_eq!(
        from_markdown(&profile.constraints),
        expected(&[body]),
        "only the frontmatter block can retire a note; the same words in the body are text"
    );
    assert_eq!(
        std::fs::read_to_string(svc.mount.root.join(path)).unwrap(),
        format!("---\nhint: decision\n---\n{body}\n"),
        "the current note must survive synthesis byte for byte"
    );
}

#[test]
fn retired_entries_do_not_occupy_the_top_twenty_slots() {
    let (_store, _sessions, svc) = setup_service(false);
    // Each dimension is truncated to twenty entries, and every markdown entry
    // carries `evidence_count: 1`, so the sort cannot rank a retired entry
    // below the one that replaced it. Twenty retired decisions plus the survivor
    // therefore pushed the survivor out of the profile entirely.
    for i in 0..20 {
        write(
            &svc,
            &format!("facts/promoted/retired-{i:02}.md"),
            &format!(
                "---\ncategory: promoted\nsuperseded_by: current\n---\nRetired decision {i:02}.\n"
            ),
            false,
        )
        .unwrap();
    }
    write(
        &svc,
        "facts/promoted/current.md",
        "---\ncategory: promoted\n---\nThe surviving decision.\n",
        false,
    )
    .unwrap();

    let profile = synthesize_profile(&svc).unwrap();

    assert_eq!(
        from_markdown(&profile.constraints),
        expected(&["The surviving decision."]),
        "retired entries must be dropped before the top-20 truncation, not compete for it"
    );
    assert_eq!(
        from_markdown(&saved_profile(&svc).constraints),
        expected(&["The surviving decision."]),
        "the profile on disk is truncated too, so it has to hold the survivor"
    );
}
