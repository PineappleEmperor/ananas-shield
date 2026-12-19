#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::{self, Cursor, Write};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use ananas_shield::config::GovernanceConfig;
use ananas_shield::governance::mcp::serve_stdio;
use ananas_shield::governance::{EDIT_PREFIX, GovernanceGate, RECEIPT_PREFIX};
use serde_json::{Value, json};

fn scratch_tempdir() -> tempfile::TempDir {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join(".tmp");
    std::fs::create_dir_all(&base).unwrap();
    tempfile::TempDir::new_in(base).unwrap()
}

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, content).unwrap();
}

fn default_config() -> GovernanceConfig {
    GovernanceConfig::from_toml(
        r#"
schema_version = 1
rotation_seconds = 3600

[[tiers]]
name = "code"
patterns = ["src/**"]
docs = ["docs/rules.md"]

[[tiers]]
name = "specs"
patterns = ["specs/**"]
docs = ["docs/specs_rules.md"]
read_only = true
"#,
    )
    .unwrap()
}

fn setup_repo() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let scratch = scratch_tempdir();
    let repo = scratch.path().join("repo");
    let outside = scratch.path().join("outside");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&outside).unwrap();

    write_file(&repo.join("docs/rules.md"), "# Rules v1\nFollow rules.\n");
    write_file(&repo.join("docs/specs_rules.md"), "# Specs Rules\n");
    write_file(
        &repo.join("src/a.txt"),
        "line1\nline2\nline3\nline4\nline5\n",
    );
    write_file(&repo.join("src/b.txt"), "beta one\nbeta two\n");
    write_file(&repo.join("specs/design.md"), "spec content\n");
    write_file(&repo.join("README.md"), "ungoverned readme\n");
    write_file(&outside.join("secret.txt"), "outside secret\n");

    (scratch, repo, outside)
}

fn gate_with_id(repo: &Path, salt: &str, gate_id: &str, rotation: u64) -> GovernanceGate {
    GovernanceGate::with_identity(
        repo.to_path_buf(),
        default_config(),
        salt.to_owned(),
        gate_id.to_owned(),
        rotation,
    )
    .unwrap()
}

fn extract_key(text: &str, prefix: &str) -> String {
    text.split(|c: char| c.is_whitespace() || c == ',' || c == ';')
        .find(|tok| tok.starts_with(prefix))
        .unwrap_or_else(|| panic!("no key with prefix {prefix} found in:\n{text}"))
        .to_owned()
}

#[test]
fn test_key_rotation_and_previous_window_grace() {
    let (_scratch, repo, _outside) = setup_repo();
    let gate = gate_with_id(&repo, "0011223344556677", "a1b2", 100);

    // Window 0 edge case: saturating_sub(1) must not underflow.
    let docs_w0 = gate.get_docs("code", Some(0)).unwrap();
    let rkey_w0 = extract_key(&docs_w0, RECEIPT_PREFIX);
    assert!(rkey_w0.starts_with(&format!("{RECEIPT_PREFIX}-a1b2-")));
    assert!(gate.get_file("src/a.txt", Some(&rkey_w0), Some(0)).is_ok());

    // Bucket 10: key valid in bucket 10 and bucket 11 (previous-window grace), dead in bucket 12.
    let docs_w10 = gate.get_docs("code", Some(1000)).unwrap();
    let rkey_w10 = extract_key(&docs_w10, RECEIPT_PREFIX);

    let file_w10 = gate
        .get_file("src/a.txt", Some(&rkey_w10), Some(1000))
        .unwrap();
    let ekey_w10 = extract_key(&file_w10, EDIT_PREFIX);

    // Grace window in bucket 11 accepts bucket 10 receipt and edit keys.
    assert!(
        gate.get_file("src/a.txt", Some(&rkey_w10), Some(1150))
            .is_ok()
    );
    assert!(
        gate.patch_file("src/a.txt", "line2", "line2", Some(&ekey_w10), Some(1150))
            .is_ok()
    );

    // Expired in bucket 12.
    assert!(
        gate.get_file("src/a.txt", Some(&rkey_w10), Some(1200))
            .is_err()
    );
    assert!(
        gate.patch_file("src/a.txt", "line2", "line2", Some(&ekey_w10), Some(1200))
            .is_err()
    );

    // Random identity constructor produces 4-char lowercase hex gate_id and rejects rotation 0.
    let random_gate = GovernanceGate::new(repo.clone(), default_config(), None).unwrap();
    assert_eq!(random_gate.gate_id().len(), 4);
    assert!(
        random_gate
            .gate_id()
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    );
    assert!(GovernanceGate::new(repo, default_config(), Some(0)).is_err());
}

#[test]
fn test_editing_governing_doc_invalidates_keys() {
    let (_scratch, repo, _outside) = setup_repo();
    let gate = gate_with_id(&repo, "0011223344556677", "cafe", 3600);

    let docs = gate.get_docs("code", Some(7200)).unwrap();
    let rkey = extract_key(&docs, RECEIPT_PREFIX);
    let file = gate.get_file("src/a.txt", Some(&rkey), Some(7200)).unwrap();
    let ekey = extract_key(&file, EDIT_PREFIX);

    write_file(&repo.join("docs/rules.md"), "# Rules v2\nUpdated rules.\n");

    let err_r = gate
        .get_file("src/a.txt", Some(&rkey), Some(7200))
        .unwrap_err();
    assert!(err_r.to_string().contains("content the key was bound to"));
    let err_e = gate
        .patch_file("src/a.txt", "line2", "changed", Some(&ekey), Some(7200))
        .unwrap_err();
    assert!(err_e.to_string().contains("content the key was bound to"));
}

#[test]
fn test_receipt_and_edit_keys_not_interchangeable() {
    let (_scratch, repo, _outside) = setup_repo();
    let gate = gate_with_id(&repo, "0011223344556677", "beef", 3600);

    let docs = gate.get_docs("code", Some(7200)).unwrap();
    let rkey = extract_key(&docs, RECEIPT_PREFIX);
    let file = gate.get_file("src/a.txt", Some(&rkey), Some(7200)).unwrap();
    let ekey = extract_key(&file, EDIT_PREFIX);

    assert!(
        gate.get_file("src/a.txt", Some(&ekey), Some(7200)).is_err(),
        "edit key must not be accepted as receipt key"
    );
    assert!(
        gate.patch_file("src/a.txt", "line2", "new2", Some(&rkey), Some(7200))
            .is_err(),
        "receipt key must not be accepted as edit key"
    );
}

#[test]
fn test_get_file_and_patch_file_workflow_with_rolling_key() {
    let (_scratch, repo, _outside) = setup_repo();
    let gate = gate_with_id(&repo, "0011223344556677", "1234", 3600);

    // Unknown tier refused with sorted known tier names.
    let unknown_err = gate.get_docs("nope", Some(7200)).unwrap_err().to_string();
    assert!(unknown_err.contains("code"));
    assert!(unknown_err.contains("specs"));

    let docs = gate.get_docs("code", Some(7200)).unwrap();
    assert!(docs.contains("===== docs/rules.md ====="));
    assert!(docs.contains("Follow rules."));
    let rkey = extract_key(&docs, RECEIPT_PREFIX);

    // Ungoverned file refused.
    let ungov_err = gate
        .get_file("README.md", Some(&rkey), Some(7200))
        .unwrap_err()
        .to_string();
    assert!(ungov_err.contains("not governed"));

    let file_a = gate.get_file("src/a.txt", Some(&rkey), Some(7200)).unwrap();
    assert!(file_a.contains("===== src/a.txt (5 lines) ====="));
    let ekey_a = extract_key(&file_a, EDIT_PREFIX);

    // File A's key must be rejected for File B.
    assert!(
        gate.patch_file("src/b.txt", "beta one", "BETA", Some(&ekey_a), Some(7200))
            .is_err()
    );

    // Patch File A and verify unified diff + rolling key.
    let patch_out = gate
        .patch_file("src/a.txt", "line2", "lineTWO", Some(&ekey_a), Some(7200))
        .unwrap();
    assert!(patch_out.contains("1 hunk(s), +1 -1 lines"));
    assert!(patch_out.contains("-line2"));
    assert!(patch_out.contains("+lineTWO"));
    assert!(patch_out.contains("--- a/src/a.txt"));
    assert!(patch_out.contains("+++ b/src/a.txt"));

    let rolling_key = extract_key(&patch_out, EDIT_PREFIX);
    assert_ne!(rolling_key, ekey_a);

    // Old key is dead after content changed.
    assert!(
        gate.patch_file("src/a.txt", "line3", "lineTHREE", Some(&ekey_a), Some(7200))
            .is_err()
    );

    // Rolling key works for a no-change patch and reports "no textual change".
    let noop_out = gate
        .patch_file(
            "src/a.txt",
            "line3",
            "line3",
            Some(&rolling_key),
            Some(7200),
        )
        .unwrap();
    assert!(noop_out.contains("no textual change"));

    // External edit kills rolling key.
    write_file(&repo.join("src/a.txt"), "external change\n");
    assert!(
        gate.patch_file(
            "src/a.txt",
            "external",
            "ours",
            Some(&rolling_key),
            Some(7200)
        )
        .is_err()
    );
}

#[test]
fn test_patch_file_exact_match_and_creation_rules() {
    let (_scratch, repo, _outside) = setup_repo();
    let gate = gate_with_id(&repo, "0011223344556677", "5678", 3600);

    let rkey = extract_key(&gate.get_docs("code", Some(7200)).unwrap(), RECEIPT_PREFIX);
    let ekey = extract_key(
        &gate.get_file("src/a.txt", Some(&rkey), Some(7200)).unwrap(),
        EDIT_PREFIX,
    );

    // Absent old_string.
    let err_absent = gate
        .patch_file("src/a.txt", "missing-text", "x", Some(&ekey), Some(7200))
        .unwrap_err()
        .to_string();
    assert!(err_absent.contains("not found") || err_absent.contains("absent"));

    // Ambiguous old_string.
    let err_ambig = gate
        .patch_file("src/a.txt", "line", "LINE", Some(&ekey), Some(7200))
        .unwrap_err()
        .to_string();
    assert!(err_ambig.contains('5'));

    // Empty old_string on non-empty file.
    let err_empty = gate
        .patch_file("src/a.txt", "", "prepend", Some(&ekey), Some(7200))
        .unwrap_err()
        .to_string();
    assert!(err_empty.contains("empty"));

    // Create a brand new file inside a non-existent nested directory.
    let new_rel = "src/new_dir/deep/created.txt";
    let new_file_view = gate.get_file(new_rel, Some(&rkey), Some(7200)).unwrap();
    assert!(new_file_view.contains("(0 lines)"));
    let new_ekey = extract_key(&new_file_view, EDIT_PREFIX);

    let create_out = gate
        .patch_file(new_rel, "", "hello world\n", Some(&new_ekey), Some(7200))
        .unwrap();
    assert!(create_out.contains("wrote src/new_dir/deep/created.txt"));
    assert_eq!(
        std::fs::read_to_string(repo.join(new_rel)).unwrap(),
        "hello world\n"
    );
}

#[test]
fn test_read_only_tier_allows_get_file_and_refuses_patch_file() {
    let (_scratch, repo, _outside) = setup_repo();
    let gate = gate_with_id(&repo, "0011223344556677", "9abc", 3600);

    let rkey = extract_key(&gate.get_docs("specs", Some(7200)).unwrap(), RECEIPT_PREFIX);
    let view = gate
        .get_file("specs/design.md", Some(&rkey), Some(7200))
        .unwrap();
    assert!(view.contains("spec content"));
    assert!(view.contains("Read-only file:"));
    assert!(!view.contains(EDIT_PREFIX));

    let err = gate
        .patch_file(
            "specs/design.md",
            "spec content",
            "mutated",
            None,
            Some(7200),
        )
        .unwrap_err()
        .to_string();
    assert!(err.contains("read-only"));
    assert_eq!(
        std::fs::read_to_string(repo.join("specs/design.md")).unwrap(),
        "spec content\n"
    );
}

#[test]
fn test_refusal_never_leaks_any_valid_key() {
    let (_scratch, repo, _outside) = setup_repo();
    let gate = gate_with_id(&repo, "0011223344556677", "f00d", 3600);

    let rkey_curr = extract_key(&gate.get_docs("code", Some(7200)).unwrap(), RECEIPT_PREFIX);
    let rkey_prev = extract_key(&gate.get_docs("code", Some(3600)).unwrap(), RECEIPT_PREFIX);
    let ekey_curr = extract_key(
        &gate
            .get_file("src/a.txt", Some(&rkey_curr), Some(7200))
            .unwrap(),
        EDIT_PREFIX,
    );
    let ekey_prev = extract_key(
        &gate
            .get_file("src/a.txt", Some(&rkey_prev), Some(3600))
            .unwrap(),
        EDIT_PREFIX,
    );

    let err_no_receipt = gate
        .get_file("src/a.txt", None, Some(7200))
        .unwrap_err()
        .to_string();
    let err_bad_receipt = gate
        .get_file("src/a.txt", Some("wrong"), Some(7200))
        .unwrap_err()
        .to_string();
    let err_no_edit = gate
        .patch_file("src/a.txt", "line2", "x", None, Some(7200))
        .unwrap_err()
        .to_string();
    let err_bad_edit = gate
        .patch_file("src/a.txt", "line2", "x", Some("wrong"), Some(7200))
        .unwrap_err()
        .to_string();

    for msg in [err_no_receipt, err_bad_receipt, err_no_edit, err_bad_edit] {
        for secret in [&rkey_curr, &rkey_prev, &ekey_curr, &ekey_prev] {
            assert!(
                !msg.contains(secret.as_str()),
                "refusal leaked valid key {secret}: {msg}"
            );
        }
    }
}

#[test]
fn test_gate_id_diagnostics_distinguish_restart_from_stale_content() {
    let (_scratch, repo, _outside) = setup_repo();
    let gate_old = gate_with_id(&repo, "0011223344556677", "aaaa", 3600);
    let gate_new = gate_with_id(&repo, "8899aabbccddeeff", "bbbb", 3600);

    let old_docs = gate_old.get_docs("code", Some(7200)).unwrap();
    let old_rkey = extract_key(&old_docs, RECEIPT_PREFIX);
    let old_file = gate_old
        .get_file("src/a.txt", Some(&old_rkey), Some(7200))
        .unwrap();
    let old_ekey = extract_key(&old_file, EDIT_PREFIX);

    // Different gate_id -> restart diagnostic.
    let restart_err = gate_new
        .get_file("src/a.txt", Some(&old_rkey), Some(7200))
        .unwrap_err()
        .to_string();
    assert!(restart_err.contains("minted by gate aaaa"));
    assert!(restart_err.contains("this is gate bbbb"));
    assert!(restart_err.contains("restarted"));

    let restart_edit_err = gate_new
        .patch_file("src/a.txt", "line2", "x", Some(&old_ekey), Some(7200))
        .unwrap_err()
        .to_string();
    assert!(restart_edit_err.contains("minted by gate aaaa"));
    assert!(restart_edit_err.contains("this is gate bbbb"));

    // Same gate_id, changed content -> stale content diagnostic.
    write_file(&repo.join("src/a.txt"), "changed externally\n");
    let stale_err = gate_old
        .patch_file("src/a.txt", "changed", "x", Some(&old_ekey), Some(7200))
        .unwrap_err()
        .to_string();
    assert!(stale_err.contains("This is gate aaaa, the one that minted the key"));
    assert!(stale_err.contains("content the key was bound to has changed"));

    // Malformed key -> generic gate id diagnostic without restart claim.
    let malformed_err = gate_old
        .get_file("src/a.txt", Some("garbage"), Some(7200))
        .unwrap_err()
        .to_string();
    assert!(malformed_err.contains("This is gate aaaa."));
    assert!(!malformed_err.contains("restarted"));
}

#[test]
fn test_unreadable_governing_doc_fails_open() {
    let (_scratch, repo, _outside) = setup_repo();
    std::fs::remove_file(repo.join("docs/rules.md")).unwrap();

    let gate = gate_with_id(&repo, "0011223344556677", "0f0f", 3600);

    let docs_msg = gate.get_docs("code", Some(7200)).unwrap();
    assert!(docs_msg.contains("gate is OPEN"));

    // get_file succeeds without a receipt key.
    let file_msg = gate.get_file("src/a.txt", None, Some(7200)).unwrap();
    assert!(file_msg.contains("line1"));

    // patch_file succeeds without an edit key, including creating a new file.
    let patch_msg = gate
        .patch_file("src/a.txt", "line2", "OPEN2", None, Some(7200))
        .unwrap();
    assert!(patch_msg.contains("gate OPEN"));
    assert!(patch_msg.contains("+OPEN2"));
    assert!(
        std::fs::read_to_string(repo.join("src/a.txt"))
            .unwrap()
            .contains("OPEN2")
    );
}

#[test]
fn test_symlinked_governing_doc_escaping_repo_fails_closed() {
    let (_scratch, repo, outside) = setup_repo();
    let rules_path = repo.join("docs/rules.md");
    std::fs::remove_file(&rules_path).unwrap();
    symlink(outside.join("secret.txt"), &rules_path).unwrap();

    let gate = gate_with_id(&repo, "0011223344556677", "e5ca", 3600);

    let docs_err = gate.get_docs("code", Some(7200)).unwrap_err().to_string();
    assert!(docs_err.contains("escapes repository"), "err: {docs_err}");
    assert!(!docs_err.contains("outside secret"));

    let file_err = gate
        .get_file("src/a.txt", None, Some(7200))
        .unwrap_err()
        .to_string();
    assert!(file_err.contains("escapes repository"), "err: {file_err}");

    let patch_err = gate
        .patch_file("src/a.txt", "line2", "PWNED", None, Some(7200))
        .unwrap_err()
        .to_string();
    assert!(patch_err.contains("escapes repository"), "err: {patch_err}");
    assert!(
        !std::fs::read_to_string(repo.join("src/a.txt"))
            .unwrap()
            .contains("PWNED")
    );

    // Dangling symlink pointing outside the repo must also fail closed.
    std::fs::remove_file(&rules_path).unwrap();
    symlink(outside.join("missing.md"), &rules_path).unwrap();
    assert!(gate.get_docs("code", Some(7200)).is_err());
    assert!(gate.get_file("src/a.txt", None, Some(7200)).is_err());
    assert!(
        gate.patch_file("src/a.txt", "line2", "PWNED", None, Some(7200))
            .is_err()
    );
}

#[test]
fn test_safe_relpath_blocks_traversal_symlinks_and_dangling_symlinks() {
    let (_scratch, repo, outside) = setup_repo();
    let gate = gate_with_id(&repo, "0011223344556677", "d00d", 3600);
    let rkey = extract_key(&gate.get_docs("code", Some(7200)).unwrap(), RECEIPT_PREFIX);

    // Existing external symlink.
    symlink(outside.join("secret.txt"), repo.join("src/ext_link.txt")).unwrap();
    // Dangling external symlink (must still be rejected even though target does not exist).
    symlink(
        outside.join("new_dangling.txt"),
        repo.join("src/dangling_link.txt"),
    )
    .unwrap();
    // Relative dangling external symlink.
    symlink(
        "../../outside/rel_dangling.txt",
        repo.join("src/rel_dangling_link.txt"),
    )
    .unwrap();
    // Symlink loop.
    symlink("loop_b.txt", repo.join("src/loop_a.txt")).unwrap();
    symlink("loop_a.txt", repo.join("src/loop_b.txt")).unwrap();

    for bad in [
        "",
        ".",
        "src/a.txt\0.rs",
        "../outside/secret.txt",
        "/etc/passwd",
        "src/missing/../../outside/secret.txt",
        "missing/../../escape.txt",
        "src/ext_link.txt",
        "src/dangling_link.txt",
        "src/rel_dangling_link.txt",
        "src/loop_a.txt",
    ] {
        assert!(
            gate.get_file(bad, Some(&rkey), Some(7200)).is_err(),
            "get_file should reject {bad:?}"
        );
        assert!(
            gate.patch_file(bad, "", "pwned", None, Some(7200)).is_err(),
            "patch_file should reject {bad:?}"
        );
    }

    assert!(!outside.join("new_dangling.txt").exists());
    assert!(!outside.join("rel_dangling.txt").exists());

    // Legitimate non-existent nested path inside repo succeeds.
    let ok = gate
        .get_file("src/new_dir/new_file.txt", Some(&rkey), Some(7200))
        .unwrap();
    assert!(ok.contains("src/new_dir/new_file.txt (0 lines)"));
}

#[test]
fn test_locate_paths_only_and_skips_ignored_dirs_and_dir_symlinks() {
    let (_scratch, repo, outside) = setup_repo();
    write_file(&repo.join("src/hit.txt"), "needle secret-line-content\n");
    write_file(&repo.join("src/miss.txt"), "haystack\n");
    write_file(&repo.join("src/bin.dat"), "needle\0binary");
    std::fs::write(repo.join("src/nonutf8.bin"), [0xff, 0xfe, b'n', b'e']).unwrap();

    // Ignored directories must be skipped, including when targeted directly via `under`.
    for ignored in [
        ".git",
        ".tmp",
        "__pycache__",
        ".venv",
        "node_modules",
        ".pytest_cache",
        "target",
    ] {
        write_file(&repo.join(ignored).join("ignored.txt"), "needle\n");
    }
    write_file(&repo.join(".tmp/secret.txt"), "secret\n");
    write_file(&repo.join(".git/secret.txt"), "secret\n");
    write_file(&repo.join("target/debug/secret.txt"), "secret\n");
    symlink(repo.join(".git"), repo.join("src/git_link")).unwrap();

    // External directory symlink and internal directory symlink must not be followed.
    write_file(&outside.join("ext_hit.txt"), "needle\n");
    symlink(&outside, repo.join("src/ext_dir_link")).unwrap();
    write_file(&repo.join("other/internal_hit.txt"), "needle\n");
    symlink(repo.join("other"), repo.join("src/internal_dir_link")).unwrap();

    // In-repo file symlink is allowed and checked safely; external file symlink is skipped.
    symlink(repo.join("src/hit.txt"), repo.join("src/in_repo_link.txt")).unwrap();
    symlink(
        outside.join("ext_hit.txt"),
        repo.join("src/ext_file_link.txt"),
    )
    .unwrap();

    let gate = gate_with_id(&repo, "0011223344556677", "10ca", 3600);

    // Invalid regex refused.
    assert!(gate.locate("[unclosed", "").is_err());

    let hits = gate.locate("needle", "").unwrap();
    assert!(hits.contains(&"src/hit.txt".to_owned()));
    assert!(hits.contains(&"other/internal_hit.txt".to_owned()));
    assert!(hits.contains(&"src/in_repo_link.txt".to_owned()));
    assert!(hits.iter().all(|h| !h.contains("secret-line-content")));
    assert!(hits.iter().all(|h| !h.contains("ignored.txt")));
    assert!(hits.iter().all(|h| !h.contains("ext_dir_link")));
    assert!(hits.iter().all(|h| !h.contains("internal_dir_link")));
    assert!(hits.iter().all(|h| !h.contains("ext_file_link")));

    // `under` prefix scopes results.
    let scoped = gate.locate("needle", "src").unwrap();
    assert_eq!(scoped, vec!["src/hit.txt", "src/in_repo_link.txt"]);

    // Targeting an ignored directory directly (or through an in-repo symlink) returns empty.
    assert!(gate.locate("secret", ".tmp").unwrap().is_empty());
    assert!(gate.locate("secret", ".git").unwrap().is_empty());
    assert!(gate.locate("secret", "target/debug").unwrap().is_empty());
    assert!(gate.locate("secret", "src/git_link").unwrap().is_empty());

    // Cap at 200 matches (201 matching files must error).
    for i in 0..201 {
        write_file(&repo.join(format!("many/f{i:03}.txt")), "capmarker\n");
    }
    let cap_err = gate.locate("capmarker", "many").unwrap_err().to_string();
    assert!(cap_err.contains("200"));
}

#[test]
fn test_find_files_matches_glob_and_blocks_escapes() {
    let (_scratch, repo, outside) = setup_repo();
    write_file(&repo.join("src/nested/mod.rs"), "fn main() {}\n");
    write_file(&repo.join("target/debug/out.rs"), "generated\n");
    write_file(&repo.join(".tmp/scratch.rs"), "scratch\n");
    write_file(&outside.join("ext.rs"), "outside\n");
    symlink(&outside, repo.join("src/ext_dir")).unwrap();
    symlink(outside.join("ext.rs"), repo.join("src/ext_file.rs")).unwrap();

    let gate = gate_with_id(&repo, "0011223344556677", "f11e", 3600);

    // Block escapes and invalid globs.
    assert!(gate.find_files("../outside/*.rs").is_err());
    assert!(gate.find_files("src/../docs/*.md").is_err());
    assert!(gate.find_files("/etc/*.conf").is_err());
    assert!(gate.find_files("[invalid").is_err());

    let found = gate.find_files("src/**/*.rs").unwrap();
    assert_eq!(found, vec!["src/nested/mod.rs"]);
}

struct FlushTrackingWriter {
    buf: Vec<u8>,
    flushes: usize,
}

impl FlushTrackingWriter {
    fn new() -> Self {
        Self {
            buf: Vec::new(),
            flushes: 0,
        }
    }

    fn lines(&self) -> Vec<Value> {
        let text = std::str::from_utf8(&self.buf).unwrap();
        text.lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect()
    }
}

impl Write for FlushTrackingWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flushes += 1;
        Ok(())
    }
}

fn run_mcp(gate: &GovernanceGate, requests: &[String]) -> (Vec<Value>, usize) {
    let input = requests.join("\n") + "\n";
    let mut writer = FlushTrackingWriter::new();
    serve_stdio(gate, Cursor::new(input.as_bytes()), &mut writer).unwrap();
    let flushes = writer.flushes;
    (writer.lines(), flushes)
}

#[test]
fn test_mcp_initialize_and_tools_list() {
    let (_scratch, repo, _outside) = setup_repo();
    let gate = gate_with_id(&repo, "0011223344556677", "abcd", 3600);

    let requests = vec![
        String::new(),
        "   \t  ".to_owned(),
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "2024-11-05" }
        })
        .to_string(),
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "initialize",
            "params": {}
        })
        .to_string(),
        json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        })
        .to_string(),
        json!({
            "jsonrpc": "2.0",
            "method": "notifications/custom",
            "params": { "foo": "bar" }
        })
        .to_string(),
        "   ".to_owned(),
        json!({
            "jsonrpc": "2.0",
            "id": "ping-1",
            "method": "ping"
        })
        .to_string(),
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/list"
        })
        .to_string(),
    ];

    let (responses, flushes) = run_mcp(&gate, &requests);
    assert_eq!(responses.len(), 4);
    assert_eq!(flushes, 4, "must flush after every JSON-RPC response line");

    // initialize echoes client protocolVersion when non-empty.
    assert_eq!(responses[0]["jsonrpc"], "2.0");
    assert_eq!(responses[0]["id"], 1);
    assert_eq!(responses[0]["result"]["protocolVersion"], "2024-11-05");
    assert_eq!(responses[0]["result"]["serverInfo"]["name"], "governance");
    assert_eq!(
        responses[0]["result"]["serverInfo"]["version"],
        env!("CARGO_PKG_VERSION")
    );
    assert!(responses[0]["result"]["capabilities"]["tools"].is_object());

    // initialize defaults protocolVersion to 2025-03-26 when omitted.
    assert_eq!(responses[1]["id"], 2);
    assert_eq!(responses[1]["result"]["protocolVersion"], "2025-03-26");

    // ping preserves string id.
    assert_eq!(responses[2]["id"], "ping-1");
    assert_eq!(responses[2]["result"], json!({}));

    // tools/list returns exact 5 tools and exact parameter names.
    assert_eq!(responses[3]["id"], 3);
    let tools = responses[3]["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 5);

    let tool_spec = |name: &str| -> (Vec<String>, Vec<String>) {
        let tool = tools
            .iter()
            .find(|t| t["name"] == name)
            .unwrap_or_else(|| panic!("missing tool {name}"));
        let schema = &tool["inputSchema"];
        let mut props: Vec<String> = schema["properties"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        props.sort();
        let mut req: Vec<String> = schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect();
        req.sort();
        (props, req)
    };

    assert_eq!(
        tool_spec("get_docs"),
        (vec!["tier".to_owned()], vec!["tier".to_owned()])
    );
    assert_eq!(
        tool_spec("get_file"),
        (
            vec!["ReceiptKey".to_owned(), "path".to_owned()],
            vec!["path".to_owned()]
        )
    );
    assert_eq!(
        tool_spec("patch_file"),
        (
            vec![
                "EditKey".to_owned(),
                "new_string".to_owned(),
                "old_string".to_owned(),
                "path".to_owned(),
            ],
            vec![
                "new_string".to_owned(),
                "old_string".to_owned(),
                "path".to_owned(),
            ]
        )
    );
    assert_eq!(
        tool_spec("locate"),
        (
            vec!["pattern".to_owned(), "under".to_owned()],
            vec!["pattern".to_owned()]
        )
    );
    assert_eq!(
        tool_spec("find_files"),
        (vec!["glob".to_owned()], vec!["glob".to_owned()])
    );
}

#[test]
fn test_mcp_full_governed_edit_roundtrip() {
    let (_scratch, repo, _outside) = setup_repo();
    let gate = gate_with_id(&repo, "0011223344556677", "cafe", 3600);

    let (docs_res, _) = run_mcp(
        &gate,
        &[json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "get_docs",
                "arguments": { "tier": "code" }
            }
        })
        .to_string()],
    );
    let docs_text = docs_res[0]["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    let receipt_key = extract_key(docs_text, RECEIPT_PREFIX);

    let (file_res, _) = run_mcp(
        &gate,
        &[json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "get_file",
                "arguments": {
                    "path": "src/a.txt",
                    "ReceiptKey": receipt_key
                }
            }
        })
        .to_string()],
    );
    let file_text = file_res[0]["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    let edit_key = extract_key(file_text, EDIT_PREFIX);

    let (patch_res, _) = run_mcp(
        &gate,
        &[json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "patch_file",
                "arguments": {
                    "path": "src/a.txt",
                    "old_string": "line2",
                    "new_string": "lineMCP",
                    "EditKey": edit_key
                }
            }
        })
        .to_string()],
    );
    let patch_text = patch_res[0]["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(patch_res[0]["result"].get("isError").is_none());
    assert!(patch_text.contains("wrote src/a.txt"));
    assert!(patch_text.contains("-line2"));
    assert!(patch_text.contains("+lineMCP"));
    assert!(
        std::fs::read_to_string(repo.join("src/a.txt"))
            .unwrap()
            .contains("lineMCP")
    );

    let (search_res, flushes) = run_mcp(
        &gate,
        &[
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "locate",
                    "arguments": { "pattern": "lineMCP", "under": "src" }
                }
            })
            .to_string(),
            json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {
                    "name": "locate",
                    "arguments": { "pattern": "does_not_exist_anywhere" }
                }
            })
            .to_string(),
            json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "tools/call",
                "params": {
                    "name": "find_files",
                    "arguments": { "glob": "src/*.txt" }
                }
            })
            .to_string(),
            json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "tools/call",
                "params": {
                    "name": "find_files",
                    "arguments": { "glob": "src/*.zzz" }
                }
            })
            .to_string(),
        ],
    );
    assert_eq!(flushes, 4);
    assert_eq!(search_res[0]["result"]["content"][0]["text"], "src/a.txt");
    assert_eq!(
        search_res[1]["result"]["content"][0]["text"],
        "no file matches; that is not evidence of anything"
    );
    assert_eq!(
        search_res[2]["result"]["content"][0]["text"],
        "src/a.txt\nsrc/b.txt"
    );
    assert_eq!(
        search_res[3]["result"]["content"][0]["text"],
        "no file matches"
    );
}

#[test]
fn test_mcp_gate_error_returns_refused_without_crashing() {
    let (_scratch, repo, _outside) = setup_repo();
    let gate = gate_with_id(&repo, "0011223344556677", "dead", 3600);

    let requests = vec![
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "patch_file",
                "arguments": {
                    "path": "src/a.txt",
                    "old_string": "line2",
                    "new_string": "nope"
                }
            }
        })
        .to_string(),
        "{not valid json".to_owned(),
        "[1, 2, 3]".to_owned(),
        json!({ "jsonrpc": "2.0", "id": null }).to_string(),
        json!({ "jsonrpc": "2.0" }).to_string(),
        json!({
            "jsonrpc": "2.0",
            "id": "bad-method",
            "method": "unknown/method"
        })
        .to_string(),
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "no_such_tool", "arguments": {} }
        })
        .to_string(),
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "get_file", "arguments": {} }
        })
        .to_string(),
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "get_file", "arguments": { "path": "src/a.txt", "ReceiptKey": 123 } }
        })
        .to_string(),
        json!({
            "jsonrpc": "2.0",
            "id": "alive",
            "method": "ping"
        })
        .to_string(),
    ];

    let (responses, flushes) = run_mcp(&gate, &requests);
    assert_eq!(responses.len(), 9);
    assert_eq!(flushes, 9);

    // Missing EditKey -> isError: true with REFUSED: prefix.
    assert_eq!(responses[0]["id"], 1);
    assert_eq!(responses[0]["result"]["isError"], true);
    let refused_text = responses[0]["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(refused_text.starts_with("REFUSED: "));

    // Invalid JSON -> -32700 with id null.
    assert_eq!(responses[1]["id"], Value::Null);
    assert_eq!(responses[1]["error"]["code"], -32700);

    // Non-object JSON -> -32600 with id null.
    assert_eq!(responses[2]["id"], Value::Null);
    assert_eq!(responses[2]["error"]["code"], -32600);

    // Missing-method with id: null -> -32600 (missing-method notification without id is ignored).
    assert_eq!(responses[3]["id"], Value::Null);
    assert_eq!(responses[3]["error"]["code"], -32600);

    // Unknown method -> -32601 preserving string id.
    assert_eq!(responses[4]["id"], "bad-method");
    assert_eq!(responses[4]["error"]["code"], -32601);

    // Unknown tool -> -32602.
    assert_eq!(responses[5]["id"], 2);
    assert_eq!(responses[5]["error"]["code"], -32602);

    // Missing required arg -> -32602.
    assert_eq!(responses[6]["id"], 3);
    assert_eq!(responses[6]["error"]["code"], -32602);

    // Wrong-typed optional arg -> -32602.
    assert_eq!(responses[7]["id"], 4);
    assert_eq!(responses[7]["error"]["code"], -32602);

    // Server stays alive and responds to subsequent ping.
    assert_eq!(responses[8]["id"], "alive");
    assert_eq!(responses[8]["result"], json!({}));
}

fn source_rules_config() -> GovernanceConfig {
    GovernanceConfig::from_toml(
        r#"
schema_version = 1
rotation_seconds = 100

[[tiers]]
name = "reference"
patterns = ["reference/**"]
docs = ["docs/rules.md"]

[[tiers]]
name = "code"
patterns = ["src/**"]
docs = ["docs/rules.md"]

[[tiers]]
name = "ro_sources"
patterns = ["docs/ro-release/**"]
docs = ["docs/rules.md"]
read_only = true

[[source_rules]]
tiers = ["reference"]
pattern = '\b(20\d{2}\.\d{1,2})\b'
sources_dir = "docs/release/{1}"

[[source_rules]]
tiers = ["reference"]
pattern = '\b(20\d{2}\.\d{1,2})\b'
sources_dir = "docs/ro-release/{1}"
"#,
    )
    .unwrap()
}

fn setup_source_rules_repo() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let scratch = scratch_tempdir();
    let repo = scratch.path().join("repo");
    let outside = scratch.path().join("outside");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&outside).unwrap();

    write_file(&repo.join("docs/rules.md"), "# Rules\n");
    write_file(&repo.join("reference/guide.md"), "intro\nversion 2026.1\n");
    write_file(&repo.join("src/main.txt"), "version 2026.1\n");
    write_file(&repo.join("docs/release/README.md"), "top-level readme\n");
    write_file(&repo.join("docs/release/2026.1/a.md"), "release 2026.1 a\n");
    write_file(&repo.join("docs/release/2026.1/b.md"), "release 2026.1 b\n");
    write_file(
        &repo.join("docs/release/2026.1/sub/deep.md"),
        "release 2026.1 deep\n",
    );
    write_file(&repo.join("docs/release/2026.2/c.md"), "release 2026.2 c\n");
    write_file(
        &repo.join("docs/ro-release/2026.1/note.md"),
        "ro note 2026.1\n",
    );
    write_file(
        &repo.join("docs/release-other/2026.1/x.md"),
        "wrong sibling dir\n",
    );
    write_file(&outside.join("secret.md"), "outside secret\n");

    (scratch, repo, outside)
}

#[test]
fn test_source_rules_allow_get_file_without_receipt_or_edit_key() {
    let (_scratch, repo, _outside) = setup_source_rules_repo();
    let gate = GovernanceGate::with_identity(
        repo.clone(),
        source_rules_config(),
        "0011223344556677".to_owned(),
        "50ce".to_owned(),
        100,
    )
    .unwrap();

    // Untiered file inside a configured sources_dir: readable with no ReceiptKey, no EditKey issued.
    let src_out = gate
        .get_file("docs/release/2026.1/a.md", None, Some(1000))
        .unwrap();
    assert!(src_out.contains("release 2026.1 a"));
    assert!(!src_out.contains(EDIT_PREFIX));
    assert!(!src_out.contains("EditKey"));

    // Read-only tier file inside a configured sources_dir: also no ReceiptKey and no EditKey.
    let ro_out = gate
        .get_file("docs/ro-release/2026.1/note.md", None, Some(1000))
        .unwrap();
    assert!(ro_out.contains("ro note 2026.1"));
    assert!(!ro_out.contains(EDIT_PREFIX));
    assert!(!ro_out.contains("EditKey"));

    // patch_file on either remains refused.
    assert!(
        gate.patch_file("docs/release/2026.1/a.md", "a", "b", None, Some(1000))
            .is_err()
    );
    assert!(
        gate.patch_file(
            "docs/ro-release/2026.1/note.md",
            "ro",
            "rw",
            None,
            Some(1000)
        )
        .is_err()
    );

    // Non-existent file inside sources_dir is refused (not treated as an empty creatable file).
    assert!(
        gate.get_file("docs/release/2026.1/missing.md", None, Some(1000))
            .is_err()
    );

    // Files outside sources_dir templates are still refused.
    assert!(
        gate.get_file("docs/release/README.md", None, Some(1000))
            .is_err()
    );
    assert!(
        gate.get_file("docs/release-other/2026.1/x.md", None, Some(1000))
            .is_err()
    );
}

#[test]
fn test_source_rules_block_patch_until_all_matching_files_served() {
    let (_scratch, repo, _outside) = setup_source_rules_repo();
    let gate = GovernanceGate::with_identity(
        repo.clone(),
        source_rules_config(),
        "0011223344556677".to_owned(),
        "cafe".to_owned(),
        100,
    )
    .unwrap();

    let rkey = extract_key(
        &gate.get_docs("reference", Some(1000)).unwrap(),
        RECEIPT_PREFIX,
    );
    let ekey = extract_key(
        &gate
            .get_file("reference/guide.md", Some(&rkey), Some(1000))
            .unwrap(),
        EDIT_PREFIX,
    );

    // Patch touches 2026.1 (old_string) and 2026.2 (new_string) across two source rules.
    let err = gate
        .patch_file(
            "reference/guide.md",
            "version 2026.1",
            "version 2026.2",
            Some(&ekey),
            Some(1000),
        )
        .unwrap_err()
        .to_string();

    let expected = [
        "docs/release/2026.1/a.md",
        "docs/release/2026.1/b.md",
        "docs/release/2026.1/sub/deep.md",
        "docs/release/2026.2/c.md",
        "docs/ro-release/2026.1/note.md",
    ];
    let mut last_pos = 0usize;
    for path in expected {
        let pos = err[last_pos..]
            .find(path)
            .unwrap_or_else(|| panic!("expected sorted path {path} in error:\n{err}"));
        last_pos += pos + path.len();
    }
    assert_eq!(
        std::fs::read_to_string(repo.join("reference/guide.md")).unwrap(),
        "intro\nversion 2026.1\n"
    );

    // Read all but one file.
    for path in &expected[..expected.len() - 1] {
        gate.get_file(path, None, Some(1000)).unwrap();
    }
    let err_one_left = gate
        .patch_file(
            "reference/guide.md",
            "version 2026.1",
            "version 2026.2",
            Some(&ekey),
            Some(1000),
        )
        .unwrap_err()
        .to_string();
    assert!(err_one_left.contains("docs/ro-release/2026.1/note.md"));
    assert!(!err_one_left.contains("docs/release/2026.1/a.md"));

    // Read the final file; patch now succeeds.
    gate.get_file("docs/ro-release/2026.1/note.md", None, Some(1000))
        .unwrap();
    let ok = gate
        .patch_file(
            "reference/guide.md",
            "version 2026.1",
            "version 2026.2",
            Some(&ekey),
            Some(1000),
        )
        .unwrap();
    assert!(ok.contains("wrote reference/guide.md"));

    // Non-matching tier (`code`) is unaffected by rules targeting `reference`.
    let code_rkey = extract_key(&gate.get_docs("code", Some(1200)).unwrap(), RECEIPT_PREFIX);
    let code_ekey = extract_key(
        &gate
            .get_file("src/main.txt", Some(&code_rkey), Some(1200))
            .unwrap(),
        EDIT_PREFIX,
    );
    let code_ok = gate
        .patch_file(
            "src/main.txt",
            "version 2026.1",
            "version 2026.2",
            Some(&code_ekey),
            Some(1200),
        )
        .unwrap();
    assert!(code_ok.contains("wrote src/main.txt"));

    // Boundary between old_string and new_string must not fabricate a match.
    write_file(&repo.join("reference/boundary.md"), "2026\n");
    write_file(&repo.join("docs/release/2026.9/z.md"), "z\n");
    let b_ekey = extract_key(
        &gate
            .get_file("reference/boundary.md", Some(&rkey), Some(1000))
            .unwrap(),
        EDIT_PREFIX,
    );
    assert!(
        gate.patch_file(
            "reference/boundary.md",
            "2026",
            ".9",
            Some(&b_ekey),
            Some(1000)
        )
        .is_ok()
    );
}

#[test]
fn test_source_rules_skip_missing_or_empty_source_dir() {
    let (_scratch, repo, _outside) = setup_source_rules_repo();
    std::fs::create_dir_all(repo.join("docs/release/2025.1/empty-sub")).unwrap();

    let gate = GovernanceGate::with_identity(
        repo.clone(),
        source_rules_config(),
        "0011223344556677".to_owned(),
        "5c1f".to_owned(),
        100,
    )
    .unwrap();

    let rkey = extract_key(
        &gate.get_docs("reference", Some(1000)).unwrap(),
        RECEIPT_PREFIX,
    );
    let ekey = extract_key(
        &gate
            .get_file("reference/guide.md", Some(&rkey), Some(1000))
            .unwrap(),
        EDIT_PREFIX,
    );

    // 2099.1 does not exist; 2025.1 has no regular files -> both skipped.
    let ekey2 = extract_key(
        &gate
            .patch_file(
                "reference/guide.md",
                "intro",
                "see 2099.1 and 2025.1",
                Some(&ekey),
                Some(1000),
            )
            .unwrap(),
        EDIT_PREFIX,
    );
    assert_ne!(ekey2, ekey);
}

#[test]
fn test_source_rules_rotation_window_grace_and_expiry() {
    let (_scratch, repo, _outside) = setup_source_rules_repo();
    write_file(&repo.join("reference/ver.md"), "target 2026.2\n");

    let gate = GovernanceGate::with_identity(
        repo,
        source_rules_config(),
        "0011223344556677".to_owned(),
        "717e".to_owned(),
        100,
    )
    .unwrap();

    // Bucket 0 edge case (saturating_sub(1) must not underflow).
    let rkey0 = extract_key(
        &gate.get_docs("reference", Some(0)).unwrap(),
        RECEIPT_PREFIX,
    );
    let ekey0 = extract_key(
        &gate
            .get_file("reference/ver.md", Some(&rkey0), Some(0))
            .unwrap(),
        EDIT_PREFIX,
    );
    gate.get_file("docs/release/2026.2/c.md", None, Some(0))
        .unwrap();
    assert!(
        gate.patch_file(
            "reference/ver.md",
            "target 2026.2",
            "target 2026.2",
            Some(&ekey0),
            Some(0),
        )
        .is_ok()
    );

    // Served at bucket 10 (t=1000).
    let rkey10 = extract_key(
        &gate.get_docs("reference", Some(1000)).unwrap(),
        RECEIPT_PREFIX,
    );
    let ekey10 = extract_key(
        &gate
            .get_file("reference/ver.md", Some(&rkey10), Some(1000))
            .unwrap(),
        EDIT_PREFIX,
    );
    gate.get_file("docs/release/2026.2/c.md", None, Some(1000))
        .unwrap();

    // Same bucket (10) succeeds.
    assert!(
        gate.patch_file(
            "reference/ver.md",
            "target 2026.2",
            "target 2026.2",
            Some(&ekey10),
            Some(1050),
        )
        .is_ok()
    );

    // Grace bucket (11) succeeds.
    assert!(
        gate.patch_file(
            "reference/ver.md",
            "target 2026.2",
            "target 2026.2",
            Some(&ekey10),
            Some(1150),
        )
        .is_ok()
    );

    // Bucket 12: source expired, even with a fresh EditKey.
    let rkey12 = extract_key(
        &gate.get_docs("reference", Some(1200)).unwrap(),
        RECEIPT_PREFIX,
    );
    let ekey12 = extract_key(
        &gate
            .get_file("reference/ver.md", Some(&rkey12), Some(1200))
            .unwrap(),
        EDIT_PREFIX,
    );
    let expired_err = gate
        .patch_file(
            "reference/ver.md",
            "target 2026.2",
            "target 2026.2",
            Some(&ekey12),
            Some(1200),
        )
        .unwrap_err()
        .to_string();
    assert!(expired_err.contains("docs/release/2026.2/c.md"));

    // Re-read at bucket 12 -> patch succeeds at bucket 12, but refused if clock is in bucket 11.
    gate.get_file("docs/release/2026.2/c.md", None, Some(1200))
        .unwrap();
    assert!(
        gate.patch_file(
            "reference/ver.md",
            "target 2026.2",
            "target 2026.2",
            Some(&ekey12),
            Some(1150),
        )
        .is_err()
    );
    assert!(
        gate.patch_file(
            "reference/ver.md",
            "target 2026.2",
            "target 2026.2",
            Some(&ekey12),
            Some(1200),
        )
        .is_ok()
    );
}

#[test]
fn test_source_rules_reject_escaping_capture_or_symlink() {
    let (_scratch, repo, outside) = setup_source_rules_repo();
    write_file(&repo.join("reference/ref.md"), "body\n");
    symlink(&outside, repo.join("docs/ext-link")).unwrap();

    let cfg = GovernanceConfig::from_toml(
        r#"
schema_version = 1

[[tiers]]
name = "reference"
patterns = ["reference/**"]
docs = ["docs/rules.md"]

[[source_rules]]
tiers = ["reference"]
pattern = 'ref:(\S+)'
sources_dir = "docs/{1}"
"#,
    )
    .unwrap();
    let gate = GovernanceGate::with_identity(
        repo.clone(),
        cfg,
        "0011223344556677".to_owned(),
        "e5ca".to_owned(),
        3600,
    )
    .unwrap();

    let rkey = extract_key(
        &gate.get_docs("reference", Some(7200)).unwrap(),
        RECEIPT_PREFIX,
    );
    let ekey = extract_key(
        &gate
            .get_file("reference/ref.md", Some(&rkey), Some(7200))
            .unwrap(),
        EDIT_PREFIX,
    );

    // Traversal capture must fail closed.
    let err_trav = gate
        .patch_file(
            "reference/ref.md",
            "body",
            "ref:../../outside",
            Some(&ekey),
            Some(7200),
        )
        .unwrap_err()
        .to_string();
    assert!(err_trav.contains("escapes repository"), "err: {err_trav}");

    // Symlink pointing outside repo must fail closed.
    let err_sym = gate
        .patch_file(
            "reference/ref.md",
            "body",
            "ref:ext-link",
            Some(&ekey),
            Some(7200),
        )
        .unwrap_err()
        .to_string();
    assert!(err_sym.contains("escapes repository"), "err: {err_sym}");

    assert_eq!(
        std::fs::read_to_string(repo.join("reference/ref.md")).unwrap(),
        "body\n"
    );
}

#[test]
fn test_source_rules_via_mcp_stdio() {
    let (_scratch, repo, _outside) = setup_source_rules_repo();
    write_file(&repo.join("reference/mcp.md"), "start\n");

    let gate = GovernanceGate::with_identity(
        repo.clone(),
        source_rules_config(),
        "0011223344556677".to_owned(),
        "face".to_owned(),
        3600,
    )
    .unwrap();

    let (docs_res, _) = run_mcp(
        &gate,
        &[json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "get_docs", "arguments": { "tier": "reference" } }
        })
        .to_string()],
    );
    let rkey = extract_key(
        docs_res[0]["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
        RECEIPT_PREFIX,
    );

    let (file_res, _) = run_mcp(
        &gate,
        &[json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "get_file", "arguments": { "path": "reference/mcp.md", "ReceiptKey": rkey } }
        })
        .to_string()],
    );
    let ekey = extract_key(
        file_res[0]["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
        EDIT_PREFIX,
    );

    // Patch referencing 2026.2 is refused before reading docs/release/2026.2/c.md.
    let (refused_res, _) = run_mcp(
        &gate,
        &[json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "patch_file",
                "arguments": {
                    "path": "reference/mcp.md",
                    "old_string": "start",
                    "new_string": "use 2026.2",
                    "EditKey": ekey
                }
            }
        })
        .to_string()],
    );
    assert_eq!(refused_res[0]["result"]["isError"], true);
    assert!(
        refused_res[0]["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("docs/release/2026.2/c.md")
    );

    // Read source via MCP with no ReceiptKey -> no EditKey returned.
    let (src_res, _) = run_mcp(
        &gate,
        &[json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "get_file",
                "arguments": { "path": "docs/release/2026.2/c.md" }
            }
        })
        .to_string()],
    );
    assert!(src_res[0]["result"].get("isError").is_none());
    let src_text = src_res[0]["result"]["content"][0]["text"].as_str().unwrap();
    assert!(src_text.contains("release 2026.2 c"));
    assert!(!src_text.contains(EDIT_PREFIX));

    // Retry patch -> succeeds because served state persisted across serve_stdio calls on the same gate.
    let (ok_res, _) = run_mcp(
        &gate,
        &[json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "patch_file",
                "arguments": {
                    "path": "reference/mcp.md",
                    "old_string": "start",
                    "new_string": "use 2026.2",
                    "EditKey": ekey
                }
            }
        })
        .to_string()],
    );
    assert!(ok_res[0]["result"].get("isError").is_none());
    assert_eq!(
        std::fs::read_to_string(repo.join("reference/mcp.md")).unwrap(),
        "use 2026.2\n"
    );
}

#[test]
fn test_source_rules_symlinks_binary_split_patch_and_content_invalidation() {
    let (_scratch, repo, _outside) = setup_source_rules_repo();
    write_file(&repo.join("reference/split.md"), "intro\nsee 2026.X\n");

    // Add a binary (non-UTF-8) asset inside docs/release/2026.2/ -> must not deadlock patch_file.
    std::fs::write(
        repo.join("docs/release/2026.2/diagram.png"),
        [0x89, b'P', b'N', b'G', 0x00, 0xFF, 0xFE],
    )
    .unwrap();

    // Add an in-repo symlink inside docs/release/2026.2/ pointing to shared/extra.md outside sources_dir.
    write_file(&repo.join("shared/extra.md"), "shared source details\n");
    #[cfg(unix)]
    symlink(
        repo.join("shared/extra.md"),
        repo.join("docs/release/2026.2/linked.md"),
    )
    .unwrap();

    let gate = GovernanceGate::with_identity(
        repo.clone(),
        source_rules_config(),
        "0011223344556677".to_owned(),
        "b10c".to_owned(),
        3600,
    )
    .unwrap();

    let rkey = extract_key(
        &gate.get_docs("reference", Some(7200)).unwrap(),
        RECEIPT_PREFIX,
    );
    let ekey = extract_key(
        &gate
            .get_file("reference/split.md", Some(&rkey), Some(7200))
            .unwrap(),
        EDIT_PREFIX,
    );

    // Split-patch editing ".X" -> ".2" on line "see 2026.X" must still trigger source_rules for 2026.2!
    let err = gate
        .patch_file("reference/split.md", ".X", ".2", Some(&ekey), Some(7200))
        .unwrap_err()
        .to_string();
    assert!(err.contains("docs/release/2026.2/c.md"), "err: {err}");
    assert!(
        !err.contains("diagram.png"),
        "binary asset should be skipped: {err}"
    );
    assert!(err.contains("no ReceiptKey is needed"), "err: {err}");
    #[cfg(unix)]
    assert!(err.contains("shared/extra.md"), "err: {err}");

    // Read text source and symlinked source via get_file without ReceiptKey.
    gate.get_file("docs/release/2026.2/c.md", None, Some(7200))
        .unwrap();
    #[cfg(unix)]
    gate.get_file("docs/release/2026.2/linked.md", None, Some(7200))
        .unwrap();

    // Modifying a read source file on disk invalidates the cached read.
    write_file(
        &repo.join("docs/release/2026.2/c.md"),
        "updated release 2026.2 c\n",
    );
    let stale_err = gate
        .patch_file("reference/split.md", ".X", ".2", Some(&ekey), Some(7200))
        .unwrap_err()
        .to_string();
    assert!(
        stale_err.contains("docs/release/2026.2/c.md"),
        "expected modified source to require re-read: {stale_err}"
    );

    // Re-reading updated source unblocks the split patch!
    gate.get_file("docs/release/2026.2/c.md", None, Some(7200))
        .unwrap();
    let ok = gate
        .patch_file("reference/split.md", ".X", ".2", Some(&ekey), Some(7200))
        .unwrap();
    assert!(ok.contains("wrote reference/split.md"));
}

#[test]
fn test_non_utf8_doc_locate_dot_find_dot_slash_and_mcp_metadata() {
    let (_scratch, repo, _outside) = setup_repo();
    let gate = gate_with_id(&repo, "0011223344556677", "cafe", 3600);

    // locate with under="." searches repo root; find_files strips leading "./".
    assert_eq!(gate.locate("line1", ".").unwrap(), vec!["src/a.txt"]);
    assert_eq!(
        gate.find_files("./src/*.txt").unwrap(),
        vec!["src/a.txt", "src/b.txt"]
    );

    // MCP initialize negotiates protocolVersion and tools/list exposes tier enum + annotations.
    let (res, _) = run_mcp(
        &gate,
        &[
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": { "protocolVersion": "9999-01-01" }
            })
            .to_string(),
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/list"
            })
            .to_string(),
        ],
    );
    assert_eq!(res[0]["result"]["protocolVersion"], "2025-03-26");
    let tools = res[1]["result"]["tools"].as_array().unwrap();
    let get_docs_tool = tools.iter().find(|t| t["name"] == "get_docs").unwrap();
    assert_eq!(get_docs_tool["annotations"]["readOnlyHint"], true);
    let tier_enum = get_docs_tool["inputSchema"]["properties"]["tier"]["enum"]
        .as_array()
        .unwrap();
    assert!(tier_enum.iter().any(|v| v == "code"));

    // Non-UTF-8 governing doc opens gate consistently across get_docs, get_file, and patch_file.
    std::fs::write(repo.join("docs/rules.md"), [0xFF, 0xFE, 0x00]).unwrap();
    assert!(
        gate.get_docs("code", Some(7200))
            .unwrap()
            .contains("gate is OPEN")
    );
    assert!(
        gate.get_file("src/a.txt", None, Some(7200))
            .unwrap()
            .contains("gate OPEN")
    );
    assert!(
        gate.patch_file("src/a.txt", "line2", "fixed", None, Some(7200))
            .unwrap()
            .contains("gate OPEN")
    );
}
