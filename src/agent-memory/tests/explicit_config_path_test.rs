//! An explicit `--config` path must exist and be readable.
//!
//! Before this was enforced, a typo'd, unmounted or wrong `--config` path fell
//! through to the built-in defaults and the process still exited 0, so every
//! setting in the intended file (`user_id`, `base_dir`, profile, embedding,
//! limits) was dropped and memories were read from and written to the default
//! store instead of the configured one.

use std::path::Path;
use std::process::Command;

/// Run `agent-memory --config <path> info`, returning (exit success, stderr).
///
/// The config is loaded before any cgroup, namespace or mount work, so these
/// cases exercise the loader without needing a memory store.
fn run_with_config(path: &Path) -> (bool, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_agent-memory"))
        .arg("--config")
        .arg(path)
        .arg("info")
        .output()
        .expect("the agent-memory binary must run");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    (output.status.success(), stderr)
}

#[test]
fn missing_config_file_fails_and_names_the_path() {
    let dir = tempfile::tempdir().expect("a temp dir must be creatable");
    let missing = dir.path().join("absent-memory.toml");

    let (ok, stderr) = run_with_config(&missing);

    assert!(
        !ok,
        "a missing --config file must not exit 0; stderr was:\n{stderr}"
    );
    assert!(
        stderr.contains(missing.display().to_string().as_str()),
        "the error must name the path the operator gave: {stderr}"
    );
}

#[test]
fn unreadable_config_file_fails_and_names_the_path() {
    // A directory instead of a file — a unit pointing at `<conf>/` rather
    // than `<conf>/memory.toml` — is the same class of operator mistake.
    let dir = tempfile::tempdir().expect("a temp dir must be creatable");

    let (ok, stderr) = run_with_config(dir.path());

    assert!(
        !ok,
        "a directory given as --config must not exit 0; stderr was:\n{stderr}"
    );
    assert!(
        stderr.contains(dir.path().display().to_string().as_str()),
        "the error must name the path the operator gave: {stderr}"
    );
}

#[test]
fn broken_symlink_config_file_fails_and_names_the_path() {
    // A symlink whose target is not mounted (the container case from the
    // report) used to read as "absent" and silently default.
    let dir = tempfile::tempdir().expect("a temp dir must be creatable");
    let link = dir.path().join("memory.toml");
    let target = dir.path().join("not-mounted-target.toml");
    std::os::unix::fs::symlink(&target, &link).expect("a symlink must be creatable");

    let (ok, stderr) = run_with_config(&link);

    assert!(
        !ok,
        "a dangling --config symlink must not exit 0; stderr was:\n{stderr}"
    );
    assert!(
        stderr.contains(link.display().to_string().as_str()),
        "the error must name the symlink the operator gave: {stderr}"
    );
}
