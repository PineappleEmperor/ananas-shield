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
    let ekey = extract_key(&view, EDIT_PREFIX);

    let err = gate
        .patch_file(
            "specs/design.md",
            "spec content",
            "mutated",
            Some(&ekey),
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
    assert_eq!(responses.len(), 8);
    assert_eq!(flushes, 8);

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

    // Non-object JSON and missing-method notification are ignored; missing-method with id: null -> -32600.
    assert_eq!(responses[2]["id"], Value::Null);
    assert_eq!(responses[2]["error"]["code"], -32600);

    // Unknown method -> -32601 preserving string id.
    assert_eq!(responses[3]["id"], "bad-method");
    assert_eq!(responses[3]["error"]["code"], -32601);

    // Unknown tool -> -32602.
    assert_eq!(responses[4]["id"], 2);
    assert_eq!(responses[4]["error"]["code"], -32602);

    // Missing required arg -> -32602.
    assert_eq!(responses[5]["id"], 3);
    assert_eq!(responses[5]["error"]["code"], -32602);

    // Wrong-typed optional arg -> -32602.
    assert_eq!(responses[6]["id"], 4);
    assert_eq!(responses[6]["error"]["code"], -32602);

    // Server stays alive and responds to subsequent ping.
    assert_eq!(responses[7]["id"], "alive");
    assert_eq!(responses[7]["result"], json!({}));
}
