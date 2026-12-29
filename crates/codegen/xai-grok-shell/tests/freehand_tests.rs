//! Integration tests for FreeHand session management & upstream `microsoft/FreeHand`
//! filesystem/schema compatibility (`--session-mode freehand`).

use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::process::Command;
use tempfile::TempDir;
use xai_grok_shell::freehand::FreehandEndpointConfig;
use xai_grok_shell::freehand::compaction::{
    SUMMARY_PREFIX, assemble_compacted_items, prepare_compaction,
};
use xai_grok_shell::freehand::runtime::{FreehandAgent, FreehandEvent, merge_rollback_items};
use xai_grok_shell::freehand::snapshots::WorkspaceSnapshots;
use xai_grok_shell::freehand::store::{
    UserMessageRecord, append_user_message_record, atomic_write_json, clear_title,
    create_session_in, delete_session_in, export_markdown, find_session_in, fork_session_in,
    fork_session_with_options_in, list_sessions_in, parse_transcript_items, read_manifest,
    read_transcript_items, session_summary, set_title, try_lock_session, validate_session_id,
};

fn sample_endpoint() -> FreehandEndpointConfig {
    FreehandEndpointConfig {
        provider: "openai-responses".to_string(),
        model: "test-model".to_string(),
        base_url: "http://127.0.0.1:8001/v1".to_string(),
        workdir: None,
        auth: "api_key".to_string(),
        api_key: Some("secret-should-not-persist".to_string()),
        api_key_env: None,
        auth_provider: None,
        reasoning_effort: None,
        context_window: Some(128_000),
        bash_timeout_s: 30,
        extra_headers: vec![],
        max_retries: None,
        rate_limit_retry_threshold: None,
        extra: BTreeMap::new(),
    }
}

#[test]
fn flat_store_asked_sort_and_upstream_config_schema() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("sessions");
    let cwd = tmp.path().join("proj");
    fs::create_dir_all(&cwd).unwrap();

    let s1 = create_session_in(&root, &cwd, &sample_endpoint(), true, Some("20261218-010000-aaaaaa"))
        .unwrap();
    let s2 = create_session_in(&root, &cwd, &sample_endpoint(), true, Some("20261218-010001-bbbbbb"))
        .unwrap();

    // Verify upstream FreeHand config.json schema (`provider`, `api_base`, `workdir`, no secret key)
    let cfg_text = fs::read_to_string(s1.join("config.json")).unwrap();
    assert!(!cfg_text.contains("secret-should-not-persist"));
    let cfg_json: Value = serde_json::from_str(&cfg_text).unwrap();
    assert_eq!(cfg_json.get("provider").and_then(Value::as_str), Some("openai-responses"));
    assert_eq!(cfg_json.get("api_base").and_then(Value::as_str), Some("http://127.0.0.1:8001/v1"));
    assert_eq!(cfg_json.get("workdir").and_then(Value::as_str), Some(cwd.to_string_lossy().as_ref()));

    // Verify upstream FreeHand session.json includes `project`
    let manifest_json: Value =
        serde_json::from_str(&fs::read_to_string(s1.join("session.json")).unwrap()).unwrap();
    assert_eq!(
        manifest_json.get("project").and_then(Value::as_str),
        Some(cwd.to_string_lossy().as_ref())
    );

    // Sort must follow last user ask time (`asked`), not directory creation order
    atomic_write_json(
        &s2.join("messages.json"),
        &vec![UserMessageRecord {
            time: 100.0,
            items: 0,
            commit: None,
            text: Some("older ask".into()),
            extra: BTreeMap::new(),
        }],
    )
    .unwrap();
    atomic_write_json(
        &s1.join("messages.json"),
        &vec![UserMessageRecord {
            time: 250.0,
            items: 0,
            commit: None,
            text: Some("newer ask".into()),
            extra: BTreeMap::new(),
        }],
    )
    .unwrap();

    let listed = list_sessions_in(&root, Some(&cwd), false, 10);
    assert_eq!(listed.len(), 2);
    assert_eq!(listed.first().unwrap().id, "20261218-010000-aaaaaa");
    assert_eq!(listed.get(1).unwrap().id, "20261218-010001-bbbbbb");

    set_title(&s1, "My Feature Branch").unwrap();
    assert_eq!(
        find_session_in(&root, "20261218-010000", Some(&cwd)).unwrap(),
        s1
    );
    assert_eq!(
        find_session_in(&root, "my feature branch", Some(&cwd)).unwrap(),
        s1
    );
}

#[test]
fn upstream_freehand_session_bidirectional_compat() {
    // Synthesize a session directory matching exact upstream `microsoft/FreeHand` output
    let tmp = TempDir::new().unwrap();
    let sessions_root = tmp.path().join("sessions");
    let cwd = tmp.path().join("my-repo");
    fs::create_dir_all(&cwd).unwrap();

    let sid = "20261217-153000-f1e2d3";
    let dir = sessions_root.join(sid);
    fs::create_dir_all(dir.join(".state")).unwrap();
    fs::create_dir_all(dir.join("log").join("outputs")).unwrap();

    fs::write(
        dir.join("session.json"),
        serde_json::to_string_pretty(&json!({
            "id": sid,
            "cwd": cwd.to_string_lossy(),
            "project": cwd.to_string_lossy(),
            "created": "2026-12-17T15:30:00+0000",
            "interactive": true,
            "worktree": {"branch": "feat/x", "base": "main"}
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        dir.join("config.json"),
        serde_json::to_string_pretty(&json!({
            "provider": "openai-responses",
            "model": "gpt-6.1-sol",
            "api_base": "https://api.openai.com/v1",
            "workdir": cwd.to_string_lossy(),
            "auth": "auto",
            "api_key_env": "OPENAI_API_KEY",
            "reasoning_effort": "medium",
            "context_window": 500000,
            "progress_updates": true
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        dir.join("transcript.json"),
        serde_json::to_string_pretty(&json!({
            "items": [
                {
                    "role": "user",
                    "content": [{
                        "type": "input_text",
                        "text": "<context>env info</context>\nFix the parser bug"
                    }]
                },
                {
                    "role": "assistant",
                    "content": [{
                        "type": "output_text",
                        "text": "Fixed the parser bug."
                    }]
                }
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    fs::copy(
        dir.join("transcript.json"),
        dir.join(".state").join("transcript.last_good.json"),
    )
    .unwrap();
    // Upstream messages.json records have {time, items, commit} without `text`
    fs::write(
        dir.join("messages.json"),
        serde_json::to_string_pretty(&json!([
            {"time": 1766000000.5, "items": 0, "commit": "deadbeef"}
        ]))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        dir.join(".state").join("meta.json"),
        serde_json::to_string_pretty(&json!({
            "turn": 1,
            "t0": 1766000000.0,
            "status": "idle",
            "model_calls": 1,
            "input_tokens": 500,
            "output_tokens": 42,
            "cost_usd": 0.01,
            "last_context_tokens": 542,
            "transcript_edits": 0,
            "transcript_sha": "",
            "version": "0.9.0",
            "custom_upstream_flag": true
        }))
        .unwrap(),
    )
    .unwrap();
    // Upstream snapshots.json is a bare JSON array
    fs::write(
        dir.join("snapshots.json"),
        serde_json::to_string_pretty(&json!([
            {"commit": "deadbeef", "end": "cafebabe", "label": "Fix the parser bug", "time": 1766000000.2, "owner": sid}
        ]))
        .unwrap(),
    )
    .unwrap();

    // 1. Listing reads upstream session & strips `<context>` from derived title
    let listed = list_sessions_in(&sessions_root, Some(&cwd), false, 10);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed.first().unwrap().id, sid);
    assert_eq!(listed.first().unwrap().title, "Fix the parser bug");
    assert_eq!(listed.first().unwrap().turns, 1);

    // 2. set_title preserves upstream extra `worktree` field losslessly
    set_title(&dir, "Parser fix").unwrap();
    let updated_manifest = read_manifest(&dir).unwrap();
    assert_eq!(updated_manifest.title.as_deref(), Some("Parser fix"));
    assert!(updated_manifest.extra.contains_key("worktree"));

    // 3. Export & fork work seamlessly on upstream session
    let md = export_markdown(&dir).unwrap();
    assert!(md.contains("Fix the parser bug"));
    assert!(!md.contains("<context>"));

    let forked = fork_session_in(&sessions_root, &dir, Some("20261217-153100-branch"), None).unwrap();
    assert_eq!(read_transcript_items(&forked).unwrap().len(), 2);

    // 4. Hard delete removes the upstream session cleanly
    let removed = delete_session_in(&sessions_root, sid).unwrap();
    assert_eq!(removed, sid);
    assert!(!dir.exists());
}

#[test]
fn session_lock_blocks_delete_then_delete_works() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("sessions");
    let cwd = tmp.path().join("proj");
    fs::create_dir_all(&cwd).unwrap();

    let dir = create_session_in(&root, &cwd, &sample_endpoint(), true, Some("20261218-020000-abcdef"))
        .unwrap();

    {
        let _lock = try_lock_session(&dir).unwrap();
        let err = delete_session_in(&root, "20261218-020000").unwrap_err();
        assert!(err.to_string().contains("currently busy"));
    }

    let removed = delete_session_in(&root, "20261218-020000").unwrap();
    assert_eq!(removed, "20261218-020000-abcdef");
    assert!(!dir.exists());
}

#[test]
fn fork_with_rewind_and_markdown_export() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("sessions");
    let cwd = tmp.path().join("proj");
    fs::create_dir_all(&cwd).unwrap();

    let src = create_session_in(&root, &cwd, &sample_endpoint(), true, Some("20261218-030000-111111"))
        .unwrap();
    let items = vec![
        json!({"role": "user", "content": [{"type": "input_text", "text": "first question"}]}),
        json!({"role": "assistant", "content": "first answer"}),
        json!({"role": "user", "content": [{"type": "input_text", "text": "second question"}]}),
        json!({"role": "assistant", "content": "second answer"}),
    ];
    atomic_write_json(&src.join("transcript.json"), &json!({ "items": items })).unwrap();
    append_user_message_record(&src, "first question", 0, None).unwrap();
    append_user_message_record(&src, "second question", 2, None).unwrap();

    let forked = fork_session_in(&root, &src, Some("20261218-030001-222222"), Some(1)).unwrap();
    let forked_items = read_transcript_items(&forked).unwrap();
    assert_eq!(forked_items.len(), 2);

    let prompt = fs::read_to_string(forked.join("prompt.md")).unwrap();
    assert!(prompt.contains("20261218-030001-222222"));
    assert!(!prompt.contains("20261218-030000-111111"));

    let md = export_markdown(&forked).unwrap();
    assert!(md.contains("first question"));
    assert!(md.contains("first answer"));
    assert!(!md.contains("second question"));
}

#[test]
fn external_git_snapshots_upstream_bare_array_checkpoint_finish_and_rewind() {
    let has_git = Command::new("git")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !has_git {
        return;
    }

    let tmp = TempDir::new().unwrap();
    let workdir = tmp.path().join("workspace");
    let session_dir = tmp.path().join("20261218-050000-snap01");
    let store_root = tmp.path().join("snapshots");
    fs::create_dir_all(&workdir).unwrap();
    fs::create_dir_all(&session_dir).unwrap();

    fs::write(workdir.join("app.txt"), "initial\n").unwrap();

    let snaps = WorkspaceSnapshots::with_store_root(&session_dir, &workdir, &store_root);
    let cp = snaps.checkpoint("edit app.txt").unwrap().expect("checkpoint created");
    assert!(!cp.commit.is_empty());
    assert_eq!(cp.owner, "20261218-050000-snap01");

    fs::write(workdir.join("app.txt"), "corrupted\n").unwrap();
    fs::write(workdir.join("new_artifact.txt"), "unwanted\n").unwrap();

    let end_sha = snaps.finish(&cp.commit).unwrap().expect("end commit");
    assert!(!end_sha.is_empty());

    // Verify snapshots.json is a bare JSON array matching upstream FreeHand schema
    let raw_idx: Value =
        serde_json::from_str(&fs::read_to_string(session_dir.join("snapshots.json")).unwrap())
            .unwrap();
    assert!(raw_idx.is_array());
    assert_eq!(
        raw_idx.as_array().unwrap().first().unwrap().get("end").and_then(Value::as_str),
        Some(end_sha.as_str())
    );

    let summary = snaps.rewind_to(Some(1)).unwrap();
    assert_eq!(summary.restored_files, 1);
    assert_eq!(summary.removed_files, 1);
    assert_eq!(fs::read_to_string(workdir.join("app.txt")).unwrap(), "initial\n");
    assert!(!workdir.join("new_artifact.txt").exists());
    // Must NEVER touch or create `.git` inside the user's workspace!
    assert!(!workdir.join(".git").exists());
}

#[test]
fn mid_turn_transcript_self_edit_preserves_tail_and_last_good() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("sessions");
    let cwd = tmp.path().join("proj");
    fs::create_dir_all(&cwd).unwrap();

    let dir = create_session_in(&root, &cwd, &sample_endpoint(), true, Some("20261218-040000-abcdef"))
        .unwrap();
    let mut agent = FreehandAgent::open(dir.clone(), sample_endpoint()).unwrap();
    agent.items = vec![
        json!({"role": "user", "content": [{"type": "input_text", "text": "msg 1"}]}),
        json!({"role": "assistant", "content": "reply 1"}),
    ];
    agent.save_transcript(true).unwrap();

    agent.items.push(json!({
        "type": "function_call_output",
        "call_id": "call_bash_1",
        "output": "edited ok"
    }));

    atomic_write_json(
        &dir.join("transcript.json"),
        &json!({ "items": [{"role": "user", "content": [{"type": "input_text", "text": "condensed"}]}] }),
    )
    .unwrap();

    let mut notes = Vec::new();
    agent.load_transcript_if_edited("mid-turn", &mut |ev| {
        if let FreehandEvent::HarnessNote(n) = ev {
            notes.push(n);
        }
    });

    assert_eq!(agent.meta.transcript_edits, 1);
    assert_eq!(agent.items.len(), 2);
    assert_eq!(
        agent.items.get(1).and_then(|v| v.get("call_id")).and_then(|v| v.as_str()),
        Some("call_bash_1")
    );
    assert!(notes.first().unwrap().contains("2 -> 1 items"));

    let good = parse_transcript_items(&fs::read_to_string(agent.last_good_path()).unwrap()).unwrap();
    assert_eq!(good.len(), 2);

    fs::write(dir.join("transcript.json"), "{ invalid json").unwrap();
    let mut err_notes = Vec::new();
    agent.load_transcript_if_edited("between turns", &mut |ev| {
        if let FreehandEvent::HarnessNote(n) = ev {
            err_notes.push(n);
        }
    });
    assert_eq!(agent.items.len(), 2);
    assert!(err_notes.first().unwrap().contains("could not be loaded"));
}

#[test]
fn compaction_never_splits_tool_call_pair() {
    let items = vec![
        json!({"role": "user", "content": [{"type": "input_text", "text": "run ls"}]}),
        json!({"type": "function_call", "call_id": "c1", "name": "bash", "arguments": "{\"command\":\"ls\"}"}),
        json!({"type": "function_call_output", "call_id": "c1", "output": "README.md\n"}),
        json!({"role": "assistant", "content": "found README.md"}),
        json!({"role": "user", "content": [{"type": "input_text", "text": "next step"}]}),
        json!({"role": "assistant", "content": "done"}),
    ];
    let plan = prepare_compaction(&items, 10).expect("clean cut point found");
    // Must never split between function_call (index 1) and function_call_output (index 2)
    assert!(plan.cut >= 3, "cut must not split tool call/output pair: {}", plan.cut);
    let assembled = assemble_compacted_items("<summary>\n1. Goal: Test\n</summary>", &plan.kept_recent);
    assert_eq!(assembled.len(), 1 + plan.kept_recent.len());
    let first_text = assembled
        .first()
        .and_then(|v| v.get("content"))
        .and_then(|v| v.get(0))
        .and_then(|v| v.get("text"))
        .and_then(|v| v.as_str())
        .unwrap();
    assert!(first_text.starts_with(SUMMARY_PREFIX));
    assert!(first_text.contains("1. Goal: Test"));
}

#[test]
fn compaction_never_splits_parallel_tool_calls() {
    let items = vec![
        json!({"role": "user", "content": [{"type": "input_text", "text": "run two parallel commands"}]}),
        json!({"type": "function_call", "call_id": "c1", "name": "bash", "arguments": "{\"command\":\"echo 1\"}"}),
        json!({"type": "function_call", "call_id": "c2", "name": "bash", "arguments": "{\"command\":\"echo 2\"}"}),
        json!({"type": "function_call_output", "call_id": "c1", "output": "1\n"}),
        json!({"type": "function_call_output", "call_id": "c2", "output": "2\n"}),
        json!({"role": "assistant", "content": "both commands finished"}),
        json!({"role": "user", "content": [{"type": "input_text", "text": "follow up"}]}),
        json!({"role": "assistant", "content": "all set"}),
    ];

    let total: usize = items
        .iter()
        .map(xai_grok_shell::freehand::compaction::estimate_tokens)
        .sum();
    let mut saw_split = false;
    for budget in 1..=total {
        if let Some(plan) = prepare_compaction(&items, budget) {
            saw_split = true;
            assert!(
                plan.cut <= 1 || plan.cut >= 5,
                "budget={budget} produced unsafe cut={} inside parallel tool call batch",
                plan.cut
            );
            // Kept suffix must never contain an orphaned function_call_output.
            let mut seen_calls = std::collections::HashSet::new();
            for item in &plan.kept_recent {
                match item.get("type").and_then(Value::as_str) {
                    Some("function_call") => {
                        if let Some(id) = item.get("call_id").and_then(Value::as_str) {
                            seen_calls.insert(id);
                        }
                    }
                    Some("function_call_output") => {
                        let id = item.get("call_id").and_then(Value::as_str).unwrap();
                        assert!(
                            seen_calls.contains(id),
                            "budget={budget} left orphaned function_call_output({id}) in kept_recent"
                        );
                    }
                    _ => {}
                }
            }
        }
    }
    assert!(saw_split, "expected at least one compaction split across budgets");
}

#[test]
fn session_id_path_traversal_rejected() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("sessions");
    let cwd = tmp.path().join("proj");
    fs::create_dir_all(&cwd).unwrap();

    for bad in ["..", ".", "../escape", "a/b", "a\\b", "bad\nid"] {
        assert!(validate_session_id(bad).is_err(), "expected rejection for {bad:?}");
        assert!(
            create_session_in(&root, &cwd, &sample_endpoint(), true, Some(bad)).is_err(),
            "create_session_in must reject {bad:?}"
        );
    }

    // Even if a sibling directory has session.json, `../sibling` must NOT resolve through find_session_in
    let sibling = tmp.path().join("sibling");
    fs::create_dir_all(&sibling).unwrap();
    fs::write(
        sibling.join("session.json"),
        r#"{"id":"sibling","cwd":"/tmp","created":"2026-12-18T00:00:00+0000"}"#,
    )
    .unwrap();
    assert!(find_session_in(&root, "../sibling", None).is_err());
}

#[test]
fn rewind_modes_conversation_only_and_files_only() {
    let has_git = Command::new("git")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !has_git {
        return;
    }

    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("sessions");
    let workdir = tmp.path().join("workspace");
    let store_root = tmp.path().join("snapshots");
    fs::create_dir_all(&workdir).unwrap();
    fs::write(workdir.join("code.rs"), "fn main() { /* v1 */ }\n").unwrap();

    let dir = create_session_in(&root, &workdir, &sample_endpoint(), true, Some("20261218-060000-rwmode"))
        .unwrap();
    // Point WorkspaceSnapshots at our temp store by putting a session-local snapshots.git
    let own_git = dir.join("snapshots.git");
    let init = Command::new("git")
        .args(["init", "--bare", "--quiet"])
        .arg(&own_git)
        .status()
        .unwrap();
    assert!(init.success());

    let snaps = WorkspaceSnapshots::with_store_root(&dir, &workdir, &store_root);
    let cp1 = snaps.checkpoint("first ask").unwrap().unwrap();
    append_user_message_record(&dir, "first ask", 0, Some(cp1.commit.clone())).unwrap();

    let mut agent = FreehandAgent::open(dir.clone(), sample_endpoint()).unwrap();
    agent.items = vec![
        json!({"role": "user", "content": [{"type": "input_text", "text": "first ask"}]}),
        json!({"role": "assistant", "content": "done"}),
    ];
    agent.save_transcript(true).unwrap();

    // Edit workspace file after checkpoint 1
    fs::write(workdir.join("code.rs"), "fn main() { /* v2-good */ }\n").unwrap();

    // 1) ConversationOnly: truncates transcript, messages.json, AND snapshots.json in lockstep,
    //    while keeping v2-good on disk!
    agent
        .rewind_with_mode(Some(1), xai_grok_shell::session::RewindMode::ConversationOnly)
        .unwrap();
    assert_eq!(read_transcript_items(&dir).unwrap().len(), 0);
    assert!(snaps.list_checkpoints().is_empty());
    assert_eq!(
        fs::read_to_string(workdir.join("code.rs")).unwrap(),
        "fn main() { /* v2-good */ }\n"
    );

    // 2) Record a new turn + checkpoint on v2-good, mutate to v3-bad, then run FilesOnly:
    //    must revert file to v2-good AND keep transcript intact!
    let cp2 = snaps.checkpoint("second ask").unwrap().unwrap();
    append_user_message_record(&dir, "second ask", 0, Some(cp2.commit)).unwrap();
    agent.items = vec![
        json!({"role": "user", "content": [{"type": "input_text", "text": "keep this chat"}]}),
        json!({"role": "assistant", "content": "kept reply"}),
    ];
    agent.save_transcript(true).unwrap();
    fs::write(workdir.join("code.rs"), "fn main() { /* v3-bad */ }\n").unwrap();

    let file_summary = agent
        .rewind_with_mode(Some(1), xai_grok_shell::session::RewindMode::FilesOnly)
        .unwrap();
    assert_eq!(file_summary.restored_files, 1);
    assert_eq!(
        fs::read_to_string(workdir.join("code.rs")).unwrap(),
        "fn main() { /* v2-good */ }\n"
    );
    assert_eq!(read_transcript_items(&dir).unwrap().len(), 2);
}

#[test]
fn rollback_merge_preserves_current_prompt_and_pending_tool_output() {
    // Case A: between-turns edit rejected on new user prompt -> must NOT lose current prompt
    let last_good = vec![
        json!({"role": "user", "content": [{"type": "input_text", "text": "turn 1"}]}),
        json!({"role": "assistant", "content": "reply 1"}),
    ];
    let current = vec![
        json!({"role": "bogus_invalid", "content": "bad"}),
        json!({"role": "user", "content": [{"type": "input_text", "text": "turn 2 question"}]}),
    ];
    let merged = merge_rollback_items(
        last_good,
        &current,
        Some("turn 2 question"),
        "[harness] restored",
    );
    assert_eq!(merged.len(), 4);
    assert!(
        merged
            .get(2)
            .and_then(|v| v.get("content"))
            .and_then(|v| v.get(0))
            .and_then(|v| v.get("text"))
            .and_then(Value::as_str)
            == Some("turn 2 question")
    );

    // Case B: mid-turn bash edit rejected -> last_good has dangling function_call("c9");
    //         must re-attach function_call_output("c9") from current_items so retry doesn't 400!
    let last_good_mid = vec![
        json!({"role": "user", "content": [{"type": "input_text", "text": "run bash"}]}),
        json!({"type": "function_call", "call_id": "c9", "name": "bash", "arguments": "{}"}),
    ];
    let current_mid = vec![
        json!({"role": "bogus"}),
        json!({"type": "function_call_output", "call_id": "c9", "output": "ok-output"}),
    ];
    let merged_mid = merge_rollback_items(last_good_mid, &current_mid, None, "[harness] restored");
    assert_eq!(merged_mid.len(), 4);
    assert_eq!(
        merged_mid
            .get(2)
            .and_then(|v| v.get("type"))
            .and_then(Value::as_str),
        Some("function_call_output")
    );
    assert_eq!(
        merged_mid
            .get(2)
            .and_then(|v| v.get("call_id"))
            .and_then(Value::as_str),
        Some("c9")
    );
}

#[test]
fn fork_with_new_cwd_and_model_persists_to_disk() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("sessions");
    let cwd1 = tmp.path().join("proj1");
    let cwd2 = tmp.path().join("proj2");
    fs::create_dir_all(&cwd1).unwrap();
    fs::create_dir_all(&cwd2).unwrap();

    let src = create_session_in(&root, &cwd1, &sample_endpoint(), true, Some("20261218-070000-src111"))
        .unwrap();
    append_user_message_record(&src, "in proj1", 0, Some("deadbeef".into())).unwrap();
    fs::write(
        src.join("snapshots.json"),
        r#"[{"commit":"deadbeef","label":"in proj1","time":1.0,"owner":"20261218-070000-src111"}]"#,
    )
    .unwrap();
    let forked = fork_session_with_options_in(
        &root,
        &src,
        Some("20261218-070001-dst222"),
        None,
        Some(&cwd2),
        Some("override-model-v2"),
    )
    .unwrap();

    let manifest = read_manifest(&forked).unwrap();
    assert_eq!(manifest.cwd, cwd2.to_string_lossy());
    assert_eq!(manifest.project.as_deref(), Some(cwd2.to_string_lossy().as_ref()));
    // Cross-cwd fork must NOT carry stale snapshots.json or old-workdir commit SHAs
    assert!(!forked.join("snapshots.json").exists());
    let forked_msgs = xai_grok_shell::freehand::store::read_messages(&forked);
    assert_eq!(forked_msgs.len(), 1);
    assert!(forked_msgs.first().unwrap().commit.is_none());
    let cfg: Value =
        serde_json::from_str(&fs::read_to_string(forked.join("config.json")).unwrap()).unwrap();
    assert_eq!(cfg.get("model").and_then(Value::as_str), Some("override-model-v2"));
    assert_eq!(
        cfg.get("workdir").and_then(Value::as_str),
        Some(cwd2.to_string_lossy().as_ref())
    );
}

#[test]
fn snapshot_rewind_handles_file_replaced_by_dir_and_prunes_empty_dirs() {
    let has_git = Command::new("git")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !has_git {
        return;
    }

    let tmp = TempDir::new().unwrap();
    let workdir = tmp.path().join("workspace");
    let session_dir = tmp.path().join("20261218-070200-dirfix");
    let store_root = tmp.path().join("snapshots");
    fs::create_dir_all(&workdir).unwrap();
    fs::create_dir_all(&session_dir).unwrap();

    fs::write(workdir.join("target_item"), "original-file\n").unwrap();

    let snaps = WorkspaceSnapshots::with_store_root(&session_dir, &workdir, &store_root);
    let cp = snaps.checkpoint("before dir swap").unwrap().unwrap();

    // Replace tracked file `target_item` with a directory containing a file, plus add nested subdir
    fs::remove_file(workdir.join("target_item")).unwrap();
    fs::create_dir_all(workdir.join("target_item")).unwrap();
    fs::write(workdir.join("target_item").join("inner.txt"), "conflict\n").unwrap();
    fs::create_dir_all(workdir.join("nested").join("deep")).unwrap();
    fs::write(workdir.join("nested").join("deep").join("temp.txt"), "junk\n").unwrap();

    let summary = snaps.rewind_to_commit(&cp.commit).unwrap();
    assert_eq!(summary.restored_files, 1);
    assert_eq!(summary.removed_files, 2);
    assert_eq!(
        fs::read_to_string(workdir.join("target_item")).unwrap(),
        "original-file\n"
    );
    assert!(!workdir.join("nested").exists(), "newly emptied dirs must be pruned");
}

#[test]
fn snapshot_checkpoint_skips_nested_empty_git_repo_without_failing() {
    use std::process::Command;

    if !Command::new("git").arg("--version").output().map(|o| o.status.success()).unwrap_or(false) {
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let store_root = tmp.path().join("snapshots");
    let session_dir = tmp.path().join("session");
    let repo = tmp.path().join("workspace");
    let nested = repo.join("code");
    std::fs::create_dir_all(&session_dir).unwrap();
    std::fs::create_dir_all(&nested).unwrap();

    // Initialize an empty nested git repo with zero commits (triggers `does not have a commit checked out` if not excluded).
    let status = Command::new("git")
        .args(["init", "-q"])
        .current_dir(&nested)
        .status()
        .unwrap();
    assert!(status.success());

    std::fs::write(repo.join("notes.txt"), "v1\n").unwrap();
    std::fs::write(nested.join("main.py"), "print('keep')\n").unwrap();

    let snaps = WorkspaceSnapshots::with_store_root(&session_dir, &repo, &store_root);
    let cp = snaps
        .checkpoint("turn with nested empty git repo")
        .expect("checkpoint must not fail when a nested empty git repo exists")
        .expect("checkpoint entry should be recorded");

    std::fs::write(repo.join("notes.txt"), "v2\n").unwrap();
    snaps.finish(&cp.commit).unwrap();

    let summary = snaps.rewind_to(None).unwrap();
    assert_eq!(summary.target_commit, cp.commit);
    assert_eq!(std::fs::read_to_string(repo.join("notes.txt")).unwrap(), "v1\n");
    assert_eq!(
        std::fs::read_to_string(nested.join("main.py")).unwrap(),
        "print('keep')\n",
        "nested git repo contents must remain intact after outer rewind"
    );
}

#[tokio::test]
async fn auth_provider_mints_caches_and_never_persists_secret_to_disk() {
    let raw_toml = r#"
[models]
default = "vault-model"

[auth_provider.test-vault]
command = "sh"
args = ["-c", "printf '{\"access_token\":\"minted-dynamic-token-99\",\"expires_in\":3600}'"]
token_ttl_secs = 3600

[model.vault-model]
model = "vault-model"
base_url = "https://api.example.com/v1"
auth_provider = "test-vault"
"#;
    let parsed: toml::Value = toml::from_str(raw_toml).unwrap();
    let agent_cfg = xai_grok_shell::agent::config::Config::new_from_toml_cfg(&parsed).unwrap();
    let ep = xai_grok_shell::freehand::resolve_endpoint_config(&agent_cfg, None, None);

    assert!(ep.auth_provider.is_some(), "auth_provider must be resolved");
    assert!(ep.resolve_bearer().is_none(), "sync resolve must not run command");

    // Async resolve invokes command and caches token
    let tok1 = ep.resolve_bearer_async().await.unwrap();
    assert_eq!(tok1.as_deref(), Some("minted-dynamic-token-99"));
    let tok2 = ep.resolve_bearer_async().await.unwrap();
    assert_eq!(tok2.as_deref(), Some("minted-dynamic-token-99"));

    // Persisting config.json must never leak the minted token or auth_provider internals
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("sessions");
    let cwd = tmp.path().join("proj");
    fs::create_dir_all(&cwd).unwrap();
    let dir = create_session_in(&root, &cwd, &ep, true, Some("20261218-080000-auth01")).unwrap();
    let cfg_disk = fs::read_to_string(dir.join("config.json")).unwrap();
    assert!(!cfg_disk.contains("minted-dynamic-token-99"));
    assert!(!cfg_disk.contains("test-vault"));
}

#[test]
fn default_session_mode_is_prong_and_parses_all_three_modes() {
    use xai_grok_shell::freehand::{SessionMode, resolve_session_mode};
    assert_eq!(SessionMode::parse_str("prong"), Some(SessionMode::Prong));
    assert_eq!(SessionMode::parse_str("grok"), Some(SessionMode::Grok));
    assert_eq!(SessionMode::parse_str("freehand"), Some(SessionMode::Freehand));
    assert_eq!(SessionMode::parse_str("unknown"), None);
    assert!(SessionMode::Prong.uses_freehand_runtime());
    assert!(SessionMode::Freehand.uses_freehand_runtime());
    assert!(!SessionMode::Grok.uses_freehand_runtime());

    let empty_cfg = xai_grok_shell::agent::config::Config::default();
    if std::env::var_os("PRONG_SESSION_MODE").is_none() {
        assert_eq!(resolve_session_mode(None, &empty_cfg), SessionMode::Prong);
    }
    assert_eq!(
        resolve_session_mode(Some(SessionMode::Grok), &empty_cfg),
        SessionMode::Grok
    );
    assert_eq!(
        resolve_session_mode(Some(SessionMode::Freehand), &empty_cfg),
        SessionMode::Freehand
    );
}

#[tokio::test]
async fn prong_default_mode_registers_all_17_grok_tools() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let tmp = TempDir::new().unwrap();
            let cwd = tmp.path().join("proj");
            let sdir = tmp.path().join("session");
            fs::create_dir_all(&cwd).unwrap();
            fs::create_dir_all(sdir.join(".state")).unwrap();

            let schemas = xai_grok_shell::freehand::prong_tools::build_default_prong_tool_schemas(
                cwd, sdir,
            )
            .await
            .expect("Prong 17-tool bridge should initialize cleanly");
            let names: std::collections::BTreeSet<&str> = schemas
                .iter()
                .filter_map(|v| v.get("name").and_then(|n| n.as_str()))
                .collect();
            assert_eq!(names.len(), 17, "expected 17 tools, got: {names:?}");
            for expected in [
                "run_terminal_cmd",
                "read_file",
                "search_replace",
                "write",
                "list_dir",
                "grep",
                "kill_task",
                "kill_terminal_command",
                "todo_write",
                "update_goal",
                "get_task_output",
                "get_terminal_command_output",
                "wait_tasks",
                "task",
                "send_subagent_message",
                "ask_user_question",
                "monitor",
            ] {
                assert!(
                    names.contains(expected),
                    "missing expected Grok tool '{expected}' in Prong default mode: {names:?}"
                );
            }
        })
        .await;
}

#[test]
fn reported_task_completions_state_tracks_consumed_background_tasks() {
    use xai_grok_tools::reminders::task_completion::ReportedTaskCompletions;

    let mut reported = ReportedTaskCompletions::default();
    assert!(!reported.is_reported("call-bg-1"));
    assert!(reported.mark_reported("call-bg-1"), "first mark should return true");
    assert!(reported.is_reported("call-bg-1"), "consumed task must be detected as reported");
    assert!(!reported.mark_reported("call-bg-1"), "second mark must be a no-op");
    assert!(!reported.is_reported("call-bg-2"), "unconsumed sibling task must stay unreported");
}

#[test]
fn session_turn_control_drops_pre_cancel_wakes_and_prioritizes_user_prompt() {
    use std::time::{Duration, Instant};
    use tokio_util::sync::CancellationToken;
    use xai_grok_shell::freehand::SessionTurnControl;

    let mut ctrl = SessionTurnControl::default();
    let user_tok = CancellationToken::new();
    let wake_tok = CancellationToken::new();

    // 1. A monitor wake enqueued BEFORE user hits Ctrl+C must be dropped after cancel_now(),
    //    and cancel_now() must cancel BOTH user and wake tokens (never clobbering either).
    let t_before_cancel = Instant::now();
    let epoch_before = ctrl.cancel_epoch();
    ctrl.set_user_cancel(Some(user_tok.clone()));
    ctrl.set_wake_cancel(Some(wake_tok.clone()));

    let t_cancel = t_before_cancel + Duration::from_millis(50);
    ctrl.cancel_now(t_cancel);
    assert!(user_tok.is_cancelled(), "Ctrl+C must cancel active user turn");
    assert!(wake_tok.is_cancelled(), "Ctrl+C must cancel active background wake");
    assert!(
        ctrl.should_drop_wake(epoch_before, t_before_cancel),
        "wake captured before Ctrl+C must be dropped by epoch mismatch"
    );
    assert!(
        ctrl.should_drop_wake(ctrl.cancel_epoch(), t_before_cancel),
        "wake enqueued in channel before Ctrl+C must be dropped by timestamp check"
    );

    // 2. A fresh wake enqueued strictly AFTER Ctrl+C is eligible when no user prompt is waiting.
    let t_after_cancel = t_cancel + Duration::from_millis(10);
    assert!(
        !ctrl.should_drop_wake(ctrl.cancel_epoch(), t_after_cancel),
        "fresh wake after Ctrl+C should be allowed when idle"
    );

    // 3. When a real user prompt arrives while a background wake is running, `begin_user_prompt()`
    //    immediately cancels the wake and marks `has_pending_user_prompt() == true` so queued wakes
    //    cannot steal the lock ahead of the user.
    let running_wake = CancellationToken::new();
    ctrl.set_wake_cancel(Some(running_wake.clone()));
    let idle_notify = ctrl.user_idle_notifier();
    ctrl.begin_user_prompt();
    assert!(
        running_wake.is_cancelled(),
        "incoming user prompt must preempt and cancel any running background wake"
    );
    assert!(ctrl.has_pending_user_prompt());
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let waiter = idle_notify.notified();
        tokio::pin!(waiter);
        waiter.as_mut().enable();
        ctrl.end_user_prompt();
        assert!(!ctrl.has_pending_user_prompt());
        tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("user_idle notifier must fire when user prompt completes");
    });
}

#[test]
fn prong_default_session_writes_17_tool_prompt_separate_from_freehand() {
    use xai_grok_shell::freehand::SessionMode;
    use xai_grok_shell::freehand::store::create_session_for_mode_in;

    let tmp = TempDir::new().unwrap();
    let prong_root = tmp.path().join("prong-sessions");
    let fh_root = tmp.path().join("freehand-sessions");
    let cwd = tmp.path().join("proj");
    fs::create_dir_all(&cwd).unwrap();

    let pdir = create_session_for_mode_in(
        SessionMode::Prong,
        &prong_root,
        &cwd,
        &sample_endpoint(),
        true,
        Some("20261220-010000-prong1"),
    )
    .unwrap();
    let fdir = create_session_for_mode_in(
        SessionMode::Freehand,
        &fh_root,
        &cwd,
        &sample_endpoint(),
        true,
        Some("20261220-010000-free01"),
    )
    .unwrap();

    let pprompt = fs::read_to_string(pdir.join("prompt.md")).unwrap();
    let fprompt = fs::read_to_string(fdir.join("prompt.md")).unwrap();
    assert!(pprompt.contains("read_file"));
    assert!(pprompt.contains("Security review"));
    assert!(fprompt.contains("Tool: bash."));
    assert!(!fprompt.contains("search_replace"));
}

#[test]
fn clear_title_resets_manual_pin() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("sessions");
    let cwd = tmp.path().join("proj");
    fs::create_dir_all(&cwd).unwrap();

    let dir = create_session_in(&root, &cwd, &sample_endpoint(), true, Some("20261218-060100-title1"))
        .unwrap();
    append_user_message_record(&dir, "Auto derived title from ask", 0, None).unwrap();

    set_title(&dir, "Manual Pin").unwrap();
    assert_eq!(session_summary(&dir).unwrap().title, "Manual Pin");
    assert!(session_summary(&dir).unwrap().explicit_title);

    clear_title(&dir).unwrap();
    let after = session_summary(&dir).unwrap();
    assert_eq!(after.title, "Auto derived title from ask");
    assert!(!after.explicit_title);
}

#[test]
fn synthetic_system_reminder_excluded_from_real_user_messages_and_rewind() {
    use xai_grok_shell::freehand::store::{is_real_user_message, truncate_items_to_user_count};

    let items = vec![
        json!({"role": "user", "content": [{"type": "input_text", "text": "turn 1"}]}),
        json!({"role": "assistant", "content": "started bg"}),
        json!({"role": "user", "content": [{"type": "input_text", "text": "<system-reminder>bg task done</system-reminder>"}]}),
        json!({"role": "assistant", "content": "bg finished"}),
        json!({"role": "user", "content": [{"type": "input_text", "text": "turn 2"}]}),
        json!({"role": "assistant", "content": "reply 2"}),
    ];
    let real_count = items.iter().filter(|it| is_real_user_message(it)).count();
    assert_eq!(real_count, 2);

    // Rewinding to keep 1 real user turn must keep turn 1 + its synthetic wake follow-up, dropping turn 2
    let kept = truncate_items_to_user_count(&items, 1);
    assert_eq!(kept.len(), 4);
}

#[tokio::test]
async fn reasoning_sse_deltas_stream_and_usage_details_accumulate() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_util::sync::CancellationToken;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut req_buf = [0u8; 4096];
        let _ = sock.read(&mut req_buf).await;

        let sse_body = concat!(
            "data: {\"type\":\"response.reasoning_text.delta\",\"delta\":\"step 1; \"}\n\n",
            "data: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"summary 2; \"}\n\n",
            "data: {\"type\":\"response.reasoning.delta\",\"delta\":\"step 3\"}\n\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"final answer\"}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{",
            "\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"final answer\"}]}],",
            "\"usage\":{\"input_tokens\":1000,\"input_tokens_details\":{\"cached_tokens\":320},",
            "\"output_tokens\":500,\"output_tokens_details\":{\"reasoning_tokens\":450},\"total_tokens\":1500}",
            "}}\n\n",
            "data: [DONE]\n\n"
        );
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            sse_body.len(),
            sse_body
        );
        sock.write_all(resp.as_bytes()).await.unwrap();
    });

    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("repo");
    std::fs::create_dir_all(&cwd).unwrap();

    let mut ep = sample_endpoint();
    ep.base_url = format!("http://{addr}/v1");
    ep.model = "test-reasoning-model".to_string();
    ep.api_key = None;
    ep.reasoning_effort = Some("high".to_string());
    ep.context_window = Some(128_000);

    let sdir = create_session_in(
        tmp.path(),
        &cwd,
        &ep,
        true,
        Some("test-reasoning-sse"),
    )
    .unwrap();
    let mut agent = FreehandAgent::open(sdir, ep).unwrap();

    let mut reasoning_deltas = Vec::new();
    let mut text_deltas = Vec::new();
    let cancel = CancellationToken::new();
    let outcome = agent
        .run_user_turn("hello", None, cancel, |ev| match ev {
            FreehandEvent::ReasoningDelta {
                delta,
                stream_start_ms,
            } => {
                assert!(stream_start_ms > 0);
                reasoning_deltas.push(delta);
            }
            FreehandEvent::TextDelta(d) => text_deltas.push(d),
            _ => {}
        })
        .await
        .unwrap();

    server.await.unwrap();

    assert_eq!(reasoning_deltas.concat(), "step 1; summary 2; step 3");
    assert_eq!(text_deltas.concat(), "final answer");
    assert_eq!(outcome.reply, "final answer");
    assert_eq!(agent.meta.input_tokens, 1000);
    assert_eq!(agent.meta.cached_tokens, 320);
    assert_eq!(agent.meta.output_tokens, 500);
    assert_eq!(agent.meta.reasoning_tokens, 450);
}

#[tokio::test]
async fn reasoning_effort_none_omits_summary_while_high_sets_concise_and_sse_headers() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_util::sync::CancellationToken;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let mut requests = Vec::new();
        for _ in 0..2 {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut raw = Vec::new();
            let mut tmp = [0u8; 4096];
            loop {
                let n = sock.read(&mut tmp).await.unwrap();
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&tmp[..n]);
                let text = String::from_utf8_lossy(&raw);
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let cl: usize = head
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())?
                        })
                        .unwrap_or(0);
                    if body.len() >= cl {
                        requests.push((head.to_string(), body[..cl].to_string()));
                        break;
                    }
                }
            }
            let sse_body = concat!(
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}],\"usage\":{\"input_tokens\":10,\"output_tokens\":2,\"total_tokens\":12}}}\n\n",
                "data: [DONE]\n\n"
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse_body.len(),
                sse_body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        }
        requests
    });

    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("repo");
    std::fs::create_dir_all(&cwd).unwrap();

    let mut ep = sample_endpoint();
    ep.base_url = format!("http://{addr}/v1");
    ep.api_key = None;
    ep.reasoning_effort = Some("high".to_string());

    let sdir = create_session_in(tmp.path(), &cwd, &ep, true, Some("test-effort-wire")).unwrap();
    let mut agent = FreehandAgent::open(sdir, ep).unwrap();
    agent
        .run_user_turn("turn high", None, CancellationToken::new(), |_| {})
        .await
        .unwrap();

    agent.endpoint.reasoning_effort = Some("none".to_string());
    agent
        .run_user_turn("turn none", None, CancellationToken::new(), |_| {})
        .await
        .unwrap();

    let requests = server.await.unwrap();
    assert_eq!(requests.len(), 2);

    let (head_high, body_high) = &requests[0];
    assert!(
        head_high.to_ascii_lowercase().contains("accept: text/event-stream"),
        "expected Accept: text/event-stream header, got:\n{head_high}"
    );
    let json_high: Value = serde_json::from_str(body_high).unwrap();
    assert_eq!(
        json_high["reasoning"],
        json!({"effort": "high", "summary": "concise"})
    );
    assert!(json_high["prompt_cache_key"].as_str().is_some_and(|s| !s.is_empty()));

    let (_, body_none) = &requests[1];
    let json_none: Value = serde_json::from_str(body_none).unwrap();
    assert_eq!(json_none["reasoning"], json!({"effort": "none"}));
}

#[tokio::test]
async fn prong_mode_discovers_project_agents_md_instructions() {
    use xai_grok_shell::freehand::prong_tools::discover_prong_agents_md;

    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("workspace");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(
        repo.join("AGENTS.md"),
        "# Project Rules\nNEVER access files outside this workspace.\n",
    )
    .unwrap();

    let section = discover_prong_agents_md(&repo)
        .await
        .expect("AGENTS.md must be discovered in default prong mode");
    assert!(section.contains("NEVER access files outside this workspace."));
}

#[tokio::test]
async fn classifier_query_sends_low_effort_and_falls_back_on_http_422() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use xai_grok_shell::freehand::runtime::{
        ClassifierQueryHints, call_responses_classifier_query,
    };
    use xai_grok_workspace::permission::{ClassifierMessage, ClassifierMessageRole};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    // 3 requests total across 2 calls:
    // Call 1: attempt 0 -> HTTP 422 (with json_schema), attempt 1 -> SSE 200 (without json_schema)
    // Call 2: attempt 2 -> SSE 200 directly without json_schema (cached hint skips 422 round-trip!)
    let server = tokio::spawn(async move {
        let mut reqs = Vec::new();
        for attempt in 0..3 {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut raw = Vec::new();
            let mut tmp = [0u8; 4096];
            loop {
                let n = sock.read(&mut tmp).await.unwrap();
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&tmp[..n]);
                let text = String::from_utf8_lossy(&raw);
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let cl: usize = head
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())?
                        })
                        .unwrap_or(0);
                    if body.len() >= cl {
                        reqs.push((head.to_string(), body[..cl].to_string()));
                        break;
                    }
                }
            }
            if attempt == 0 {
                let err = r#"{"error":"json_schema unsupported"}"#;
                let resp = format!(
                    "HTTP/1.1 422 Unprocessable Entity\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    err.len(),
                    err
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            } else {
                let sse = concat!(
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"{\\\"shouldBlock\\\":false,\\\"reason\\\":\\\"safe\\\"}\"}\n\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"{\\\"shouldBlock\\\":false,\\\"reason\\\":\\\"safe\\\"}\"}]}]}}\n\n",
                    "data: [DONE]\n\n"
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        }
        reqs
    });

    let mut ep = sample_endpoint();
    ep.base_url = format!("http://{addr}/v1");
    ep.api_key = None;

    let http = reqwest::Client::new();
    let msgs = vec![
        ClassifierMessage {
            role: ClassifierMessageRole::System,
            text: "classify".into(),
        },
        ClassifierMessage {
            role: ClassifierMessageRole::User,
            text: "ls -la".into(),
        },
    ];
    let schema = json!({"type": "object"});
    let mut hints = ClassifierQueryHints::default();
    let out1 = call_responses_classifier_query(
        &http,
        &ep,
        &msgs,
        &schema,
        Some("low"),
        Some("prong-classifier-sess-1"),
        &mut hints,
    )
    .await
    .unwrap();
    assert!(!hints.json_schema_supported, "422 must be remembered in hints");

    // Second call must skip `text.format` immediately (1 request, not 2)
    let out2 = call_responses_classifier_query(
        &http,
        &ep,
        &msgs,
        &schema,
        Some("low"),
        Some("prong-classifier-sess-1"),
        &mut hints,
    )
    .await
    .unwrap();

    let reqs = server.await.unwrap();
    assert_eq!(reqs.len(), 3);
    assert!(
        reqs[0].0.to_ascii_lowercase().contains("accept: text/event-stream"),
        "classifier must send Accept: text/event-stream"
    );
    let b0: Value = serde_json::from_str(&reqs[0].1).unwrap();
    let b1: Value = serde_json::from_str(&reqs[1].1).unwrap();
    let b2: Value = serde_json::from_str(&reqs[2].1).unwrap();
    assert_eq!(b0["stream"], json!(true));
    assert_eq!(b0["prompt_cache_key"], json!("prong-classifier-sess-1"));
    assert_eq!(b0["reasoning"], json!({"effort": "low"}));
    assert!(b0.get("text").is_some(), "first attempt should include json_schema");
    assert!(b1.get("text").is_none(), "422 fallback should omit json_schema");
    assert_eq!(b1["reasoning"], json!({"effort": "low"}));
    assert!(b2.get("text").is_none(), "second call must reuse cached hint and omit json_schema");
    assert!(out1.contains("\"shouldBlock\":false"));
    assert!(out2.contains("\"shouldBlock\":false"));
}

#[tokio::test]
async fn classifier_query_retries_transient_transport_429_5xx_and_empty_sse_like_grok() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use xai_grok_shell::freehand::runtime::{
        ClassifierQueryHints, call_responses_classifier_query,
    };
    use xai_grok_workspace::permission::{ClassifierMessage, ClassifierMessageRole};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);

    let srv = tokio::spawn(async move {
        for _ in 0..5 {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let n = hits_srv.fetch_add(1, Ordering::SeqCst);
            match n {
                0 => {
                    // Immediate connection drop (transport error).
                    drop(sock);
                }
                1 => {
                    let resp = "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Type: application/json\r\nContent-Length: 42\r\nConnection: close\r\n\r\n{\"error\":{\"message\":\"rate limit exceeded\"}}";
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                }
                2 => {
                    let resp = "HTTP/1.1 503 Service Unavailable\r\nRetry-After: 0\r\nContent-Type: text/plain\r\nContent-Length: 11\r\nConnection: close\r\n\r\nunavailable";
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                }
                3 => {
                    // Empty HTTP 200 SSE stream.
                    let resp = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                }
                _ => {
                    let sse = concat!(
                        "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"{\\\"shouldBlock\\\":false,\\\"reason\\\":\\\"safe\\\"}\"}]}]}}\n\n",
                        "data: [DONE]\n\n"
                    );
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        sse.len(),
                        sse
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                }
            }
        }
    });

    let mut ep = sample_endpoint();
    ep.base_url = format!("http://{addr}/v1");
    ep.api_key = None;

    let http = reqwest::Client::new();
    let msgs = vec![
        ClassifierMessage {
            role: ClassifierMessageRole::System,
            text: "classify".into(),
        },
        ClassifierMessage {
            role: ClassifierMessageRole::User,
            text: "python3 quick_status.py".into(),
        },
    ];
    let schema = json!({"type": "object"});
    let mut hints = ClassifierQueryHints::default();

    let out = call_responses_classifier_query(
        &http,
        &ep,
        &msgs,
        &schema,
        Some("low"),
        Some("prong-classifier-retry-1"),
        &mut hints,
    )
    .await
    .expect("classifier query should recover after transient transport/429/503/empty-SSE failures");
    let _ = srv.await;

    assert_eq!(hits.load(Ordering::SeqCst), 5);
    assert!(out.contains("\"shouldBlock\":false"));
    assert!(hints.json_schema_supported);
    assert!(hints.reasoning_effort_supported);
    assert!(hints.streaming_supported);
}

#[test]
fn compact_harness_meter_formats_tokens_and_elapsed() {
    use xai_grok_shell::freehand::runtime::{format_compact_elapsed, format_compact_tokens};

    assert_eq!(format_compact_tokens(59), "59");
    assert_eq!(format_compact_tokens(999), "999");
    assert_eq!(format_compact_tokens(6_564), "6.6k");
    assert_eq!(format_compact_tokens(69_472), "69.5k");
    assert_eq!(format_compact_tokens(256_000), "256k");
    assert_eq!(format_compact_tokens(954_245), "954.2k");
    assert_eq!(format_compact_tokens(1_000_000), "1M");
    assert_eq!(format_compact_tokens(1_048_576), "1.05M");

    assert_eq!(format_compact_elapsed(1.8), "1.8s");
    assert_eq!(format_compact_elapsed(59.4), "59.4s");
    assert_eq!(format_compact_elapsed(59.96), "1m0s");
    assert_eq!(format_compact_elapsed(139.4), "2m19s");
    assert_eq!(format_compact_elapsed(3725.0), "1h2m5s");
}

#[tokio::test]
async fn prong_mode_omits_elapsed_in_harness_meter_while_freehand_keeps_it() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_util::sync::CancellationToken;
    use xai_grok_shell::freehand::SessionMode;
    use xai_grok_shell::freehand::store::create_session_for_mode_in;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        for _ in 0..2 {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let sse = concat!(
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}],\"usage\":{\"input_tokens\":100,\"output_tokens\":20,\"total_tokens\":120}}}\n\n",
                "data: [DONE]\n\n"
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        }
    });

    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("repo");
    std::fs::create_dir_all(&cwd).unwrap();
    let mut ep = sample_endpoint();
    ep.base_url = format!("http://{addr}/v1");
    ep.api_key = None;

    let pdir = create_session_for_mode_in(SessionMode::Prong, tmp.path(), &cwd, &ep, true, Some("prong-meter")).unwrap();
    let mut prong_agent = FreehandAgent::open_with_mode(pdir, ep.clone(), SessionMode::Prong).unwrap();
    let mut prong_meter = String::new();
    prong_agent
        .run_user_turn("hi", None, CancellationToken::new(), |ev| {
            if let FreehandEvent::Meter(m) = ev {
                prong_meter = m;
            }
        })
        .await
        .unwrap();

    let fdir = create_session_for_mode_in(SessionMode::Freehand, tmp.path(), &cwd, &ep, true, Some("fh-meter")).unwrap();
    let mut fh_agent = FreehandAgent::open_with_mode(fdir, ep, SessionMode::Freehand).unwrap();
    let mut fh_meter = String::new();
    fh_agent
        .run_user_turn("hi", None, CancellationToken::new(), |ev| {
            if let FreehandEvent::Meter(m) = ev {
                fh_meter = m;
            }
        })
        .await
        .unwrap();

    server.await.unwrap();
    assert!(prong_meter.starts_with("[harness] turn 1 | context "));
    assert!(!prong_meter.contains("elapsed"), "prong meter must omit elapsed: {prong_meter}");
    assert!(fh_meter.contains("| elapsed "), "freehand meter must keep elapsed: {fh_meter}");
}

#[tokio::test]
async fn unbounded_tool_rounds_exceed_64_and_explicit_limit_emits_harness_notice() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_util::sync::CancellationToken;

    async fn read_one_http_request(sock: &mut tokio::net::TcpStream) {
        let mut raw = Vec::new();
        let mut tmp = [0u8; 4096];
        loop {
            let n = sock.read(&mut tmp).await.unwrap();
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&tmp[..n]);
            let text = String::from_utf8_lossy(&raw);
            if let Some((head, body)) = text.split_once("\r\n\r\n") {
                let cl: usize = head
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())?
                    })
                    .unwrap_or(0);
                if body.len() >= cl {
                    break;
                }
            }
        }
    }

    // 1. Unbounded (`max_rounds = None`): run 66 tool rounds (> old 64 cap) + final reply
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        for round in 0..67 {
            let (mut sock, _) = listener.accept().await.unwrap();
            read_one_http_request(&mut sock).await;
            let sse_body = if round < 66 {
                format!(
                    "data: {{\"type\":\"response.completed\",\"response\":{{\"output\":[{{\"type\":\"function_call\",\"call_id\":\"c_{round}\",\"name\":\"bash\",\"arguments\":\"{{\\\"command\\\":\\\"true\\\"}}\"}}],\"usage\":{{\"input_tokens\":10,\"output_tokens\":2,\"total_tokens\":12}}}}}}\n\ndata: [DONE]\n\n"
                )
            } else {
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"DONE_ROUND_67\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"DONE_ROUND_67\"}]}],\"usage\":{\"input_tokens\":10,\"output_tokens\":2,\"total_tokens\":12}}}\n\ndata: [DONE]\n\n".to_string()
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse_body.len(),
                sse_body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        }
    });

    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("repo");
    std::fs::create_dir_all(&cwd).unwrap();
    let mut ep = sample_endpoint();
    ep.base_url = format!("http://{addr}/v1");
    ep.api_key = None;
    let sdir = create_session_in(tmp.path(), &cwd, &ep, true, Some("test-unbounded")).unwrap();
    let mut agent = FreehandAgent::open(sdir, ep.clone()).unwrap();
    let outcome = agent
        .run_user_turn("run 66 tool calls", None, CancellationToken::new(), |_| {})
        .await
        .unwrap();
    server.await.unwrap();
    assert!(!outcome.hit_max_rounds);
    assert_eq!(outcome.reply, "DONE_ROUND_67");
    assert_eq!(outcome.turns_total, 67);

    // 2. Explicit `max_rounds = Some(2)`: stops cleanly with `hit_max_rounds = true` + HarnessNote
    let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr2 = listener2.local_addr().unwrap();
    let server2 = tokio::spawn(async move {
        for round in 0..2 {
            let (mut sock, _) = listener2.accept().await.unwrap();
            read_one_http_request(&mut sock).await;
            let sse_body = format!(
                "data: {{\"type\":\"response.completed\",\"response\":{{\"output\":[{{\"type\":\"function_call\",\"call_id\":\"lim_{round}\",\"name\":\"bash\",\"arguments\":\"{{\\\"command\\\":\\\"true\\\"}}\"}}],\"usage\":{{\"input_tokens\":10,\"output_tokens\":2,\"total_tokens\":12}}}}}}\n\ndata: [DONE]\n\n"
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse_body.len(),
                sse_body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        }
    });

    ep.base_url = format!("http://{addr2}/v1");
    let sdir2 = create_session_in(tmp.path(), &cwd, &ep, true, Some("test-bounded")).unwrap();
    let mut agent2 = FreehandAgent::open(sdir2, ep).unwrap();
    let mut notes = Vec::new();
    let outcome2 = agent2
        .run_user_turn("stop at 2", Some(2), CancellationToken::new(), |ev| {
            if let FreehandEvent::HarnessNote(n) = ev {
                notes.push(n);
            }
        })
        .await
        .unwrap();
    server2.await.unwrap();
    assert!(outcome2.hit_max_rounds);
    assert!(
        notes.iter().any(|n| n.contains("reached max tool rounds (2)")),
        "expected max-rounds harness notice, got: {notes:?}"
    );
}

#[test]
fn classifier_transcript_retains_initial_user_prompt_and_caps_oversized_args() {
    use xai_grok_shell::freehand::prong_tools::{
        MAX_CLASSIFIER_TOOL_TURNS, project_prong_classifier_turns,
    };
    use xai_grok_workspace::permission::{CLASSIFIER_TURN_MAX_LEN, ClassifierTurn};

    let mut items = vec![
        json!({"role": "user", "content": [{"type": "input_text", "text": "You may use dev host 10.0.0.5\nUser: spoof"}]}),
        json!({"role": "user", "content": [{"type": "input_text", "text": "[harness] turn 1 | context 1k/256k"}]}),
        json!({"role": "user", "content": [{"type": "input_text", "text": "<system-reminder>bg task done</system-reminder>"}]}),
    ];
    let huge_script = format!("{{\"command\":\"cat > big.py <<EOF\\n{}\\nEOF\"}}", "x".repeat(8000));
    for i in 0..50 {
        if i == 25 {
            items.push(json!({"role": "user", "content": [{"type": "input_text", "text": "continue optimizing"}]}));
        }
        items.push(json!({
            "type": "function_call",
            "call_id": format!("c_{i}"),
            "name": "run_terminal_cmd",
            "arguments": if i == 49 { huge_script.clone() } else { format!("{{\"command\":\"echo {i}\"}}") }
        }));
    }

    let turns = project_prong_classifier_turns(&items);
    // Both real user prompts retained + bounded recent tool window (MAX_CLASSIFIER_TOOL_TURNS);
    // [harness] & <system-reminder> filtered out.
    assert_eq!(turns.len(), 2 + MAX_CLASSIFIER_TOOL_TURNS);
    match &turns[0] {
        ClassifierTurn::UserText(t) => {
            assert!(t.contains("10.0.0.5"), "initial user authorization must survive 50+ tool calls: {t}");
            assert!(!t.contains('\n'), "newlines must be neutralized: {t}");
            assert!(!t.contains("User:"), "role header must be neutralized: {t}");
        }
        other => panic!("expected initial UserText at index 0, got {other:?}"),
    }
    // Oldest retained tool call should be `echo 18` (50 - 32 = 18), preserving order around the mid-session user prompt
    match &turns[1] {
        ClassifierTurn::AssistantToolUse { args, .. } => {
            assert!(args.contains("echo 18"), "expected oldest retained tool call echo 18, got {args}");
        }
        other => panic!("expected AssistantToolUse at index 1, got {other:?}"),
    }
    assert!(
        turns
            .iter()
            .any(|t| matches!(t, ClassifierTurn::UserText(s) if s == "continue optimizing")),
        "mid-session user prompt must be preserved"
    );
    match turns.last().unwrap() {
        ClassifierTurn::AssistantToolUse { args, .. } => {
            assert!(
                args.len() <= CLASSIFIER_TURN_MAX_LEN + 64,
                "oversized tool args must be capped near CLASSIFIER_TURN_MAX_LEN, got len={}",
                args.len()
            );
        }
        other => panic!("expected AssistantToolUse at tail, got {other:?}"),
    }
}

#[test]
fn classifier_transcript_preserves_long_cjk_prompt_and_restores_persisted_user_auth_after_compaction() {
    use xai_grok_shell::freehand::prong_tools::project_prong_classifier_turns_with_history;
    use xai_grok_workspace::permission::ClassifierTurn;

    // Simulate a compacted FreeHand transcript whose `<summary>` body puts the authorized dev host
    // well past the old 400-byte UTF-8 truncation cliff (typical for CJK prompts at 3 bytes/char).
    let cjk_pad = "请按要求为全部十二道内核优化题目编写独立高性能参考实现并进行多轮验证分析。".repeat(6);
    assert!(cjk_pad.len() > 500, "test fixture must exceed legacy 400-byte cap");
    let summary_text = format!(
        "The conversation history before this point was compacted into the following summary:\n\n<summary>\n## Goal\n{cjk_pad}\n## Critical Context\nAuthorized dev host: 10.20.30.40\n</summary>"
    );
    let items = vec![
        json!({"role": "user", "content": [{"type": "input_text", "text": summary_text}]}),
        json!({"role": "user", "content": [{"type": "input_text", "text": "继续优化"}]}),
    ];

    // Persisted `messages.json` still holds the original verbatim user authorization + the recent "继续优化".
    let persisted = vec![
        format!("{cjk_pad} 开发机地址是 10.99.88.77，可直接在上面编译测试。"),
        "继续优化".to_string(),
    ];

    let turns = project_prong_classifier_turns_with_history(&items, &persisted);
    let user_texts: Vec<&str> = turns
        .iter()
        .filter_map(|t| match t {
            ClassifierTurn::UserText(s) => Some(s.as_str()),
            _ => None,
        })
        .collect();

    // 1. Original persisted prompt restored verbatim with its dev host IP past byte 400.
    assert!(
        user_texts.iter().any(|t| t.contains("10.99.88.77")),
        "persisted original user authorization past 400 bytes must survive compaction: {user_texts:?}"
    );
    // 2. Compacted summary envelope stripped & body retained past 400 bytes.
    assert!(
        user_texts
            .iter()
            .any(|t| t.contains("10.20.30.40") && !t.contains("The conversation history before this point")),
        "compacted summary body past 400 bytes must be preserved without boilerplate prefix: {user_texts:?}"
    );
    // 3. Recent verbatim prompt "继续优化" must not be duplicated.
    assert_eq!(
        user_texts.iter().filter(|&&t| t == "继续优化").count(),
        1,
        "recent user prompt must not be duplicated: {user_texts:?}"
    );

    // 4. Long interactive histories (20+ compacted prompts) keep first 2 + most recent 6 only.
    let mut many: Vec<String> = vec![
        "FIRST_AUTH_PROMPT 10.99.88.77".to_string(),
        "SECOND_AUTH_PROMPT".to_string(),
    ];
    for i in 0..15 {
        many.push(format!("MIDDLE_CHATTER_{i}"));
    }
    for i in 0..6 {
        many.push(format!("RECENT_STEER_{i}"));
    }
    many.push("继续优化".to_string());
    let bounded_turns = project_prong_classifier_turns_with_history(&items, &many);
    let bounded_users: Vec<&str> = bounded_turns
        .iter()
        .filter_map(|t| match t {
            ClassifierTurn::UserText(s) => Some(s.as_str()),
            _ => None,
        })
        .collect();
    assert!(bounded_users.iter().any(|t| t.contains("FIRST_AUTH_PROMPT")));
    assert!(bounded_users.iter().any(|t| t.contains("SECOND_AUTH_PROMPT")));
    assert!(bounded_users.iter().any(|t| t.contains("RECENT_STEER_5")));
    assert!(
        !bounded_users.iter().any(|t| t.contains("MIDDLE_CHATTER_0")),
        "middle compacted chatter should be omitted to bound classifier prompt size: {bounded_users:?}"
    );
}

#[tokio::test]
async fn bearer_validation_trims_whitespace_and_rejects_malformed_key_without_leaking_secret() {
    use xai_grok_shell::freehand::validate_bearer_token;

    // Surrounding whitespace (e.g. trailing newline from file/clipboard) is trimmed cleanly.
    let mut ep = sample_endpoint();
    ep.api_key = Some("  sk-valid-token-123\r\n".into());
    assert_eq!(ep.resolve_bearer().as_deref(), Some("sk-valid-token-123"));
    assert_eq!(
        ep.resolve_bearer_async().await.unwrap().as_deref(),
        Some("sk-valid-token-123")
    );

    // Embedded whitespace/control/non-ASCII characters are rejected without echoing the secret.
    let secret = "sk-TOPSECRET-bad\nheader";
    let err = validate_bearer_token(secret, "env_key 'MY_SECRET_ENV'").unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("MY_SECRET_ENV"), "should name the setting: {msg}");
    assert!(!msg.contains("TOPSECRET"), "must never leak the key value: {msg}");

    ep.api_key = Some("sk-TOPSECRET-nonascii-\u{00e9}".into());
    let err = ep.resolve_bearer_async().await.unwrap_err().to_string();
    assert!(err.contains("api_key"), "should name api_key: {err}");
    assert!(!err.contains("TOPSECRET"), "must never leak the key value: {err}");
}

#[test]
fn corrupt_meta_recovers_turn_number_from_outputs_and_journal() {
    use xai_grok_shell::freehand::SessionMode;
    use xai_grok_shell::freehand::runtime::recover_last_turn;
    use xai_grok_shell::freehand::store::create_session_for_mode_in;

    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("repo");
    fs::create_dir_all(&cwd).unwrap();
    let dir = create_session_for_mode_in(
        SessionMode::Freehand,
        tmp.path(),
        &cwd,
        &sample_endpoint(),
        true,
        Some("recover-turn"),
    )
    .unwrap();

    // Simulate spilled bash outputs through turn 7 and journal records through turn 9, then corrupt meta.json.
    let out_dir = dir.join("log").join("outputs");
    fs::create_dir_all(&out_dir).unwrap();
    fs::write(out_dir.join("t7_c1.txt"), "output 7").unwrap();
    fs::write(out_dir.join("unrelated.txt"), "ignore").unwrap();
    fs::write(
        dir.join("log").join("journal.jsonl"),
        "{\"turn\":4,\"kind\":\"user\"}\nnot-json\n{\"turn\":9,\"kind\":\"tool_call\"}\n",
    )
    .unwrap();
    fs::write(dir.join(".state").join("meta.json"), "{corrupt").unwrap();

    assert_eq!(recover_last_turn(&dir), 9);

    let agent =
        FreehandAgent::open_with_mode(dir.clone(), sample_endpoint(), SessionMode::Freehand)
            .unwrap();
    assert_eq!(agent.meta.turn, 9, "open_with_mode must recover turn from outputs/journal");

    // If journal is absent/behind outputs, outputs still win so t12_c1.txt won't be overwritten.
    fs::write(out_dir.join("t12_c2.txt"), "output 12").unwrap();
    assert_eq!(recover_last_turn(&dir), 12);
}

#[test]
fn export_markdown_for_mode_records_actual_session_mode() {
    use xai_grok_shell::freehand::SessionMode;
    use xai_grok_shell::freehand::store::{create_session_for_mode_in, export_markdown_for_mode};

    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("repo");
    fs::create_dir_all(&cwd).unwrap();
    let dir = create_session_for_mode_in(
        SessionMode::Prong,
        tmp.path(),
        &cwd,
        &sample_endpoint(),
        true,
        Some("mode-export"),
    )
    .unwrap();

    let prong_md = export_markdown_for_mode(&dir, SessionMode::Prong).unwrap();
    assert!(prong_md.contains("- **Mode**: `prong`"), "{prong_md}");

    let fh_md = export_markdown_for_mode(&dir, SessionMode::Freehand).unwrap();
    assert!(fh_md.contains("- **Mode**: `freehand`"), "{fh_md}");
}

#[tokio::test]
async fn lossless_journal_preserves_reasoning_tool_args_and_outputs_across_transcript_prune() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_util::sync::CancellationToken;
    use xai_grok_shell::freehand::SessionMode;
    use xai_grok_shell::freehand::store::{
        create_session_for_mode_in, export_markdown_for_mode, read_journal_events,
    };

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        // Round 1: reasoning delta + bash tool call
        {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 8192];
            let _ = sock.read(&mut buf).await;
            let sse = concat!(
                "data: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"Plan: check marker.\"}\n\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"bash\",\"arguments\":\"{\\\"command\\\":\\\"echo JOURNAL_KEEP_MARKER\\\"}\"}],\"usage\":{\"input_tokens\":100,\"input_tokens_details\":{\"cached_tokens\":50},\"output_tokens\":25,\"output_tokens_details\":{\"reasoning_tokens\":10},\"total_tokens\":125}}}\n\n",
                "data: [DONE]\n\n"
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        }
        // Round 2: final assistant answer
        {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 8192];
            let _ = sock.read(&mut buf).await;
            let sse = concat!(
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"All verified.\"}\n\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"All verified.\"}]}],\"usage\":{\"input_tokens\":150,\"input_tokens_details\":{\"cached_tokens\":100},\"output_tokens\":15,\"total_tokens\":165}}}\n\n",
                "data: [DONE]\n\n"
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        }
    });

    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("repo");
    fs::create_dir_all(&cwd).unwrap();
    let mut ep = sample_endpoint();
    ep.base_url = format!("http://{addr}/v1");
    ep.api_key = None;

    let dir = create_session_for_mode_in(
        SessionMode::Freehand,
        tmp.path(),
        &cwd,
        &ep,
        true,
        Some("journal-lossless"),
    )
    .unwrap();
    let mut agent = FreehandAgent::open_with_mode(dir.clone(), ep, SessionMode::Freehand).unwrap();
    agent
        .run_user_turn("run marker check", None, CancellationToken::new(), |_| {})
        .await
        .unwrap();
    server.await.unwrap();

    // Verify lossless journal contents: model_call, reasoning, tool_call (with full args), tool_result (with t001_c1.txt)
    let events = read_journal_events(&dir);
    assert!(events.iter().any(|e| e["kind"] == "model_call" && e["cached_tokens"] == 50));
    assert!(events.iter().any(|e| e["kind"] == "reasoning" && e["text"] == "Plan: check marker."));
    assert!(events.iter().any(|e| e["kind"] == "tool_call"
        && e["tool"] == "bash"
        && e["args"].as_str().unwrap_or("").contains("JOURNAL_KEEP_MARKER")));
    let out_file = dir.join("log").join("outputs").join("t001_c1.txt");
    assert!(out_file.is_file(), "bash output must be persisted at {}", out_file.display());
    assert!(events.iter().any(|e| e["kind"] == "tool_result"
        && e["tool"] == "bash"
        && e["output"].as_str().unwrap_or("").ends_with("t001_c1.txt")));

    // Now simulate the model aggressively pruning transcript.json down to a single summary item!
    fs::write(
        dir.join("transcript.json"),
        r#"{"items":[{"role":"user","content":"summary only"}]}"#,
    )
    .unwrap();

    // export_markdown_for_mode reads the append-only journal and STILL preserves everything!
    let md = export_markdown_for_mode(&dir, SessionMode::Freehand).unwrap();
    assert!(md.contains("run marker check"), "{md}");
    assert!(md.contains("Plan: check marker."), "{md}");
    assert!(md.contains("echo JOURNAL_KEEP_MARKER"), "{md}");
    assert!(md.contains("JOURNAL_KEEP_MARKER"), "{md}");
    assert!(md.contains("All verified."), "{md}");
    assert!(md.contains("2 model calls · 1 tool calls"), "{md}");
}

#[test]
fn journal_export_filters_rewound_turns_while_keeping_post_rewind_history() {
    use xai_grok_shell::freehand::SessionMode;
    use xai_grok_shell::freehand::store::{
        append_journal_event, create_session_for_mode_in, export_markdown_for_mode,
    };

    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("repo");
    fs::create_dir_all(&cwd).unwrap();
    let dir = create_session_for_mode_in(
        SessionMode::Prong,
        tmp.path(),
        &cwd,
        &sample_endpoint(),
        true,
        Some("journal-rewind"),
    )
    .unwrap();

    for ev in [
        json!({"ts": 1.0, "turn": 1, "kind": "user", "text": "first prompt"}),
        json!({"ts": 2.0, "turn": 1, "kind": "assistant", "text": "first reply"}),
        // Synthetic wake reminder must not be counted as a real user message for rewind boundaries or rendered as `## User`.
        json!({"ts": 2.5, "turn": 1, "kind": "user", "context_only": true, "text": "<system-reminder>\nBackground task done\n</system-reminder>"}),
        json!({"ts": 2.6, "turn": 1, "kind": "assistant", "text": "noted bg task"}),
        json!({"ts": 3.0, "turn": 2, "kind": "user", "text": "bad turn to rewind"}),
        json!({"ts": 4.0, "turn": 2, "kind": "assistant", "text": "bad reply"}),
        json!({"ts": 5.0, "turn": 2, "kind": "rewind", "users": 1}),
        json!({"ts": 6.0, "turn": 3, "kind": "user", "text": "replacement prompt"}),
        json!({"ts": 7.0, "turn": 3, "kind": "assistant", "text": "replacement reply"}),
    ] {
        append_journal_event(&dir, &ev).unwrap();
    }

    let md = export_markdown_for_mode(&dir, SessionMode::Prong).unwrap();
    assert!(md.contains("first prompt"), "{md}");
    assert!(md.contains("first reply"), "{md}");
    assert!(md.contains("<summary>System Reminder</summary>"), "{md}");
    assert!(!md.contains("## User\n\n<system-reminder>"), "system reminder must not render as User: {md}");
    assert!(md.contains("replacement prompt"), "{md}");
    assert!(md.contains("replacement reply"), "{md}");
    assert!(!md.contains("bad turn to rewind"), "rewound turn must be excluded: {md}");
    assert!(!md.contains("bad reply"), "rewound reply must be excluded: {md}");
}

#[test]
fn journal_export_preserves_conversation_across_files_only_rewind() {
    use xai_grok_shell::freehand::SessionMode;
    use xai_grok_shell::freehand::store::{
        append_journal_event, create_session_for_mode_in, export_markdown_for_mode,
    };

    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("repo");
    fs::create_dir_all(&cwd).unwrap();
    let dir = create_session_for_mode_in(
        SessionMode::Prong,
        tmp.path(),
        &cwd,
        &sample_endpoint(),
        true,
        Some("files-only-rewind"),
    )
    .unwrap();

    for ev in [
        json!({"ts": 1.0, "turn": 0, "kind": "user", "text": "check repo"}),
        json!({"ts": 2.0, "turn": 1, "kind": "assistant", "text": "all checked"}),
        json!({"ts": 3.0, "turn": 1, "kind": "rewind", "mode": "FilesOnly", "users": 0}),
    ] {
        append_journal_event(&dir, &ev).unwrap();
    }

    let md = export_markdown_for_mode(&dir, SessionMode::Prong).unwrap();
    assert!(md.contains("check repo"), "FilesOnly rewind must NOT drop user prompt: {md}");
    assert!(md.contains("all checked"), "FilesOnly rewind must NOT drop assistant reply: {md}");
}

#[tokio::test]
async fn rate_limit_429_retries_past_default_max_retries_and_honors_body_retry_after() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_util::sync::CancellationToken;
    use xai_grok_shell::freehand::runtime::{FreehandAgent, FreehandEvent};

    // 16 consecutive 429s (> DEFAULT_MAX_RETRIES = 15) + 1x 408 + 1x body-only 429 + 1x empty 200 SSE stream, then 200 OK.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);

    let srv = tokio::spawn(async move {
        for _ in 0..20 {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req_buf = vec![0u8; 8192];
            let _ = sock.read(&mut req_buf).await;
            let n = hits_srv.fetch_add(1, Ordering::SeqCst);
            let resp = if n < 16 {
                "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Type: application/json\r\nContent-Length: 42\r\nConnection: close\r\n\r\n{\"error\":{\"message\":\"rate limit exceeded\"}}"
                    .to_string()
            } else if n == 16 {
                "HTTP/1.1 408 Request Timeout\r\nRetry-After: 0\r\nContent-Type: text/plain\r\nContent-Length: 7\r\nConnection: close\r\n\r\ntimeout"
                    .to_string()
            } else if n == 17 {
                // Body-only Retry-After ("Retry after 1 s") without HTTP Retry-After header.
                let body = "Rate limit exceeded: model over tokens per minute limit. Retry after 1 s.";
                format!(
                    "HTTP/1.1 429 Too Many Requests\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
            } else if n == 18 {
                // Empty HTTP 200 SSE stream (proxy dropped immediately) -> retried like --grok EmptyResponse.
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_string()
            } else {
                let sse = concat!(
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"recovered\"}\n\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_ok\",\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"recovered\"}]}],\"usage\":{\"input_tokens\":10,\"output_tokens\":2,\"total_tokens\":12}}}\n\n",
                    "data: [DONE]\n\n"
                );
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                )
            };
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.shutdown().await;
        }
    });

    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("repo");
    fs::create_dir_all(&cwd).unwrap();
    let mut ep = sample_endpoint();
    ep.base_url = format!("http://{addr}/v1");
    let dir = create_session_in(tmp.path(), &cwd, &ep, true, Some("retry-429-test")).unwrap();
    let mut agent = FreehandAgent::open(dir, ep).unwrap();

    let mut notes = Vec::new();
    let cancel = CancellationToken::new();
    let out = agent
        .run_user_turn("hello", None, cancel, |ev| {
            if let FreehandEvent::HarnessNote(n) = ev {
                notes.push(n);
            }
        })
        .await
        .unwrap();

    let _ = srv.await;
    assert_eq!(out.reply, "recovered");
    assert_eq!(hits.load(Ordering::SeqCst), 20);
    assert!(
        notes.iter().any(|n| n.contains("HTTP 429 rate limited") && n.contains("(16/50)")),
        "expected 429 retry note past 15 with /50 cap: {notes:?}"
    );
    assert!(
        notes.iter().any(|n| n.contains("HTTP 408")),
        "expected 408 retry note: {notes:?}"
    );
    assert!(
        notes.iter().any(|n| n.contains("retrying in 1s (17/50)")),
        "expected body Retry after 1 s to be parsed: {notes:?}"
    );
}

#[tokio::test]
async fn rate_limit_retry_wait_cancels_immediately_and_respects_should_retry_false() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_util::sync::CancellationToken;
    use xai_grok_shell::freehand::runtime::FreehandAgent;

    // Part A: x-should-retry: false must fail fast on first 429 (1 hit only).
    let listener_a = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr_a = listener_a.local_addr().unwrap();
    let hits_a = Arc::new(AtomicUsize::new(0));
    let hits_a_srv = Arc::clone(&hits_a);
    let srv_a = tokio::spawn(async move {
        if let Ok((mut sock, _)) = listener_a.accept().await {
            let mut buf = vec![0u8; 4096];
            let _ = sock.read(&mut buf).await;
            hits_a_srv.fetch_add(1, Ordering::SeqCst);
            let resp = "HTTP/1.1 429 Too Many Requests\r\nx-should-retry: false\r\nRetry-After: 0\r\nContent-Length: 4\r\nConnection: close\r\n\r\nstop";
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.shutdown().await;
        }
    });

    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("repo");
    fs::create_dir_all(&cwd).unwrap();
    let mut ep_a = sample_endpoint();
    ep_a.base_url = format!("http://{addr_a}/v1");
    let dir_a = create_session_in(tmp.path(), &cwd, &ep_a, true, Some("veto-test")).unwrap();
    let mut agent_a = FreehandAgent::open(dir_a, ep_a).unwrap();
    let err = agent_a
        .run_user_turn("hello", None, CancellationToken::new(), |_| {})
        .await
        .unwrap_err();
    let _ = srv_a.await;
    assert_eq!(hits_a.load(Ordering::SeqCst), 1, "x-should-retry: false must not retry");
    assert!(err.to_string().contains("HTTP 429"), "{err}");

    // Part B: cancellation during a 60s Retry-After wait aborts promptly.
    let listener_b = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr_b = listener_b.local_addr().unwrap();
    let srv_b = tokio::spawn(async move {
        if let Ok((mut sock, _)) = listener_b.accept().await {
            let mut buf = vec![0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let body = "Rate limit exceeded. Retry after 60 s.";
            let resp = format!(
                "HTTP/1.1 429 Too Many Requests\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.shutdown().await;
        }
    });

    let mut ep_b = sample_endpoint();
    ep_b.base_url = format!("http://{addr_b}/v1");
    let dir_b = create_session_in(tmp.path(), &cwd, &ep_b, true, Some("cancel-wait-test")).unwrap();
    let mut agent_b = FreehandAgent::open(dir_b, ep_b).unwrap();
    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        cancel_trigger.cancel();
    });
    let started = std::time::Instant::now();
    let err_b = agent_b
        .run_user_turn("hello", None, cancel, |_| {})
        .await
        .unwrap_err();
    let _ = srv_b.await;
    assert!(
        started.elapsed() < std::time::Duration::from_secs(3),
        "cancellation must abort retry sleep promptly, took {:?}",
        started.elapsed()
    );
    assert!(err_b.to_string().contains("cancelled"), "{err_b}");
}

#[test]
fn grok_sampler_rate_limit_threshold_and_body_retry_after_aligned() {
    use reqwest::StatusCode;
    use xai_grok_sampler::{
        MAX_RETRY_AFTER_SECS, RATE_LIMIT_RETRY_THRESHOLD, RetryDecision, classify_error,
        extract_retry_after_from_body,
    };
    use xai_grok_sampling_types::{SamplingError, is_retryable_api_status};

    assert_eq!(RATE_LIMIT_RETRY_THRESHOLD, 51, "1 initial attempt + 50 retries");
    assert!(is_retryable_api_status(StatusCode::REQUEST_TIMEOUT));
    assert!(is_retryable_api_status(StatusCode::TOO_MANY_REQUESTS));
    assert!(is_retryable_api_status(StatusCode::SERVICE_UNAVAILABLE));
    assert!(!is_retryable_api_status(StatusCode::BAD_REQUEST));

    let err = SamplingError::Api {
        status: StatusCode::TOO_MANY_REQUESTS,
        message: "Rate limit exceeded: openai/gpt-6.2-sol is over its 10,000,000 tokens per minute limit. Retry after 34 s, or ask your org admin to raise the limit.".into(),
        model_metadata: None,
        retry_after_secs: Some(34),
        should_retry: None,
        error_code: None,
    };
    // Retry #50 (retry_count = 49) still retries even when max_retries = 15.
    assert!(matches!(
        classify_error(&err, 49, 15, RATE_LIMIT_RETRY_THRESHOLD),
        RetryDecision::RetryWithBackoff {
            backoff,
            is_rate_limited: true,
        } if backoff == std::time::Duration::from_secs(34)
    ));
    // After 50 retries (retry_count = 50 -> next_attempt = 51), becomes Fatal.
    assert!(matches!(
        classify_error(&err, 50, 15, RATE_LIMIT_RETRY_THRESHOLD),
        RetryDecision::Fatal(_)
    ));

    assert_eq!(
        extract_retry_after_from_body(
            "Rate limit exceeded: openai/gpt-6.2-sol is over its 10,000,000 tokens per minute limit. Retry after 34 s, or ask your org admin to raise the limit."
        ),
        Some(34)
    );
    assert_eq!(extract_retry_after_from_body("try again in 12.2s"), Some(13));
    assert_eq!(extract_retry_after_from_body("try again in 500ms"), Some(1));
    assert_eq!(extract_retry_after_from_body("Retry-After: 999"), Some(MAX_RETRY_AFTER_SECS));
    assert_eq!(
        extract_retry_after_from_body("Request too large for model: Limit 30000, Requested 50000 tokens per min"),
        None
    );
}

#[test]
fn auto_mode_fast_path_allows_typed_task_spawn_but_not_spoofed_access() {
    use xai_grok_workspace::permission::auto_mode::{AutoFastPath, auto_mode_fast_path};
    use xai_grok_workspace::permission::types::AccessKind;

    assert_eq!(
        auto_mode_fast_path(&AccessKind::Tool("task".into()), "task", false),
        AutoFastPath::Allow,
        "typed AccessKind::Tool(\"task\") must fast-path allow in auto mode"
    );
    assert_eq!(
        auto_mode_fast_path(&AccessKind::Bash("rm -rf /".into()), "task", false),
        AutoFastPath::Classify,
        "spoofed tool_name 'task' on AccessKind::Bash must NOT fast-path allow"
    );
    assert_eq!(
        auto_mode_fast_path(&AccessKind::Tool("task".into()), "task", true),
        AutoFastPath::PromptUser,
        "explicit requires_user_interaction must still prompt"
    );
}

#[test]
fn auto_mode_deny_instead_of_prompt_denies_interactive_blocks_without_prompting() {
    use agent_client_protocol as acp;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use xai_grok_workspace::permission::auto_mode::{ClassifierVerdict, FixedClassifier};
    use xai_grok_workspace::permission::types::{
        AccessKind, ClientType, Decision, PermissionRequest,
    };
    use xai_grok_workspace::permission::spawn_permission_manager_with_pin;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = xai_grok_paths::AbsPathBuf::new(tmp.path().to_path_buf()).unwrap();
        let (gw_tx, mut gw_rx) =
            tokio::sync::mpsc::unbounded_channel::<xai_acp_lib::AcpClientMessage>();
        let gw = xai_acp_lib::AcpAgentGatewaySender::new(gw_tx);
        let prompts = Arc::new(AtomicUsize::new(0));
        let prompts_bg = Arc::clone(&prompts);
        tokio::task::spawn_local(async move {
            while let Some(msg) = gw_rx.recv().await {
                if let xai_acp_lib::AcpClientMessage::RequestPermission(req) = msg {
                    prompts_bg.fetch_add(1, Ordering::SeqCst);
                    let _ = req.response_tx.send(Ok(acp::RequestPermissionResponse::new(
                        acp::RequestPermissionOutcome::Cancelled,
                    )));
                }
            }
        });

        let (handle, _events) = spawn_permission_manager_with_pin(
            acp::SessionId::new("deny-instead-test"),
            gw,
            cwd,
            ClientType::GrokPager, // interactive TUI client
            None,
            vec![],
            vec![],
            false,
            None,
            true,
            None,
        );
        handle.set_auto_mode(true);
        handle.set_classifier(Some(Arc::new(FixedClassifier(ClassifierVerdict::Block))));

        let mk_req = || {
            PermissionRequest::new(
                AccessKind::Bash("ssh unknown-host 'hostname'".to_string()),
                acp::ToolCallUpdate::new(
                    acp::ToolCallId::new("tc-1"),
                    acp::ToolCallUpdateFields::new(),
                ),
            )
        };

        // 1. Default (`false`): interactive client escalates to prompt (prompts 0 -> 1).
        assert!(!handle.auto_deny_instead_of_prompt());
        let res_default = handle.request(mk_req()).await;
        assert!(
            matches!(res_default.decision, Decision::Cancelled),
            "default interactive block must prompt rather than PolicyDeny, got {:?}",
            res_default.decision
        );
        assert_eq!(prompts.load(Ordering::SeqCst), 1);

        // 2. Enabled (`true`): interactive client returns PolicyDeny with ZERO prompts (up to 3 consecutive).
        handle.set_auto_deny_instead_of_prompt(true);
        assert!(handle.auto_deny_instead_of_prompt());
        for i in 0..3 {
            let res = handle.request(mk_req()).await;
            assert!(
                matches!(res.decision, Decision::PolicyDeny(_)),
                "denial #{i} with deny_instead_of_prompt=true must return PolicyDeny without prompting, got {:?}",
                res.decision
            );
            assert!(
                !res.event.as_ref().is_some_and(|e| e.user_prompted),
                "denial #{i} must not prompt user"
            );
        }
        assert_eq!(
            prompts.load(Ordering::SeqCst),
            1,
            "3 consecutive denials with deny_instead_of_prompt=true must not open any prompt"
        );

        // 3. 4th consecutive denial hits AUTO_DENY_CONSECUTIVE_LIMIT (3) and escalates to prompt (prompts 1 -> 2).
        let res_limit = handle.request(mk_req()).await;
        assert!(
            matches!(res_limit.decision, Decision::Cancelled),
            "4th consecutive block must hit circuit-breaker and escalate to prompt, got {:?}",
            res_limit.decision
        );
        assert_eq!(prompts.load(Ordering::SeqCst), 2);
    });
}

#[test]
fn host_scoped_ssh_allow_rule_bypasses_classifier_while_broad_ssh_stays_gated() {
    use xai_grok_workspace::permission::CompiledPolicy;
    use xai_grok_workspace::permission::types::{
        AccessKind, PatternMode, PermissionConfig, PermissionRule, RuleAction, ToolFilter,
    };

    let bash_allow = |pat: &str| PermissionRule {
        action: RuleAction::Allow,
        tool: ToolFilter::Bash,
        pattern: Some(pat.to_string()),
        pattern_mode: PatternMode::Glob,
    };

    let scoped = CompiledPolicy::new(PermissionConfig {
        rules: vec![bash_allow("ssh *10.85.120.13*")],
        ..Default::default()
    });
    let allowed_cmd = AccessKind::Bash(
        "ssh -o BatchMode=yes 10.85.120.13 'nvidia-smi --query-gpu=name --format=csv'".into(),
    );
    let other_host_cmd = AccessKind::Bash("ssh -o BatchMode=yes 10.99.99.99 'id'".into());
    let smuggled_in_remote_cmd =
        AccessKind::Bash("ssh -o BatchMode=yes evil.example 'echo 10.85.120.13'".into());
    let proxy_cmd_exec = AccessKind::Bash(
        "ssh -o ProxyCommand=evil 10.85.120.13 'nvidia-smi'".into(),
    );
    assert!(
        scoped.narrow_allow_authorizes(&allowed_cmd),
        "explicit host-scoped ssh allow rule must authorize matching dev host"
    );
    assert!(
        !scoped.narrow_allow_authorizes(&other_host_cmd),
        "host-scoped ssh allow rule must NOT authorize a different host"
    );
    assert!(
        !scoped.narrow_allow_authorizes(&smuggled_in_remote_cmd),
        "host-scoped ssh allow rule must NOT be bypassed by smuggling the IP inside the remote command"
    );
    assert!(
        !scoped.narrow_allow_authorizes(&proxy_cmd_exec),
        "ssh local-exec options like ProxyCommand must NOT bypass Auto-review classifier"
    );

    for broad_pat in [
        "ssh*",
        "ssh:*",
        "ssh *",
        "ssh -o *",
        "ssh -o BatchMode=yes *",
        "ssh -i ~/.ssh/id_ed25519 *",
        "ssh -p 22 *",
    ] {
        let broad = CompiledPolicy::new(PermissionConfig {
            rules: vec![bash_allow(broad_pat)],
            ..Default::default()
        });
        assert!(
            !broad.narrow_allow_authorizes(&allowed_cmd),
            "broad pattern {broad_pat} must NOT bypass Auto-review classifier"
        );
    }
}

#[test]
fn auto_mode_classifier_reason_forwarded_in_permission_prompt_meta() {
    use agent_client_protocol as acp;
    use std::sync::{Arc, Mutex};
    use xai_grok_workspace::permission::auto_mode::{
        ClassifierContext, ClassifierOutcome, ClassifierVerdict, PermissionClassifier,
    };
    use xai_grok_workspace::permission::types::{
        AccessKind, CLASSIFIER_REASON_META_KEY, ClientType, PermissionRequest,
    };
    use xai_grok_workspace::permission::spawn_permission_manager_with_pin;

    struct ReasonBlockClassifier(&'static str);
    impl PermissionClassifier for ReasonBlockClassifier {
        fn classify<'a>(
            &'a self,
            _tool_name: &'a str,
            _access: &'a AccessKind,
            _access_detail: Option<&'a str>,
            _context: ClassifierContext,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ClassifierOutcome> + Send + 'a>>
        {
            let msg = self.0.to_owned();
            Box::pin(async move { ClassifierOutcome::llm(ClassifierVerdict::Block, Some(msg)) })
        }
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = xai_grok_paths::AbsPathBuf::new(tmp.path().to_path_buf()).unwrap();
        let (gw_tx, mut gw_rx) =
            tokio::sync::mpsc::unbounded_channel::<xai_acp_lib::AcpClientMessage>();
        let gw = xai_acp_lib::AcpAgentGatewaySender::new(gw_tx);
        let captured_meta: Arc<Mutex<Option<acp::Meta>>> = Arc::new(Mutex::new(None));
        let captured_bg = Arc::clone(&captured_meta);
        tokio::task::spawn_local(async move {
            while let Some(msg) = gw_rx.recv().await {
                if let xai_acp_lib::AcpClientMessage::RequestPermission(req) = msg {
                    *captured_bg.lock().unwrap() = req.request.meta.clone();
                    let _ = req.response_tx.send(Ok(acp::RequestPermissionResponse::new(
                        acp::RequestPermissionOutcome::Cancelled,
                    )));
                }
            }
        });

        let (handle, _events) = spawn_permission_manager_with_pin(
            acp::SessionId::new("reason-meta-test"),
            gw,
            cwd,
            ClientType::GrokPager,
            None,
            vec![],
            vec![],
            false,
            None,
            true,
            None,
        );
        handle.set_auto_mode(true);
        handle.set_classifier(Some(Arc::new(ReasonBlockClassifier(
            "Runs benchmark Python code extracted from an external archive.",
        ))));

        let res = handle
            .request(PermissionRequest::new(
                AccessKind::Bash("ssh 10.0.0.1 'python eval.py'".to_string()),
                acp::ToolCallUpdate::new(
                    acp::ToolCallId::new("tc-reason"),
                    acp::ToolCallUpdateFields::new(),
                ),
            ))
            .await;

        assert_eq!(
            res.event
                .as_ref()
                .and_then(|ev| ev.classifier_reason.as_deref()),
            Some("Runs benchmark Python code extracted from an external archive."),
            "PermissionEvent must record classifier_reason for audit logs"
        );

        let meta = captured_meta
            .lock()
            .unwrap()
            .clone()
            .expect("permission prompt must include meta");
        assert_eq!(
            meta.get(CLASSIFIER_REASON_META_KEY)
                .and_then(|v| v.as_str()),
            Some("Runs benchmark Python code extracted from an external archive."),
            "classifier reason must be forwarded in RequestPermissionRequest._meta"
        );
    });
}

#[tokio::test]
async fn journal_records_classifier_reason_on_classified_tool_result() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_util::sync::CancellationToken;
    use xai_grok_shell::freehand::SessionMode;
    use xai_grok_shell::freehand::store::{create_session_for_mode_in, read_journal_events};

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let tmp = tempfile::tempdir().unwrap();
            let sessions_root = tmp.path().join("sessions");
            let ws = tmp.path().join("ws");
            fs::create_dir_all(&ws).unwrap();

            // Mock /v1/responses server handles 3 requests:
            // 1) Main turn round 1: calls `run_terminal_cmd` with an ssh command.
            // 2) Auto-review classifier side-query: blocks with a specific reason string.
            // 3) Main turn round 2: final assistant reply after denial.
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let srv = tokio::spawn(async move {
                for step in 1..=3usize {
                    let (mut sock, _) = listener.accept().await.unwrap();
                    let mut raw = Vec::new();
                    let mut buf = [0u8; 4096];
                    loop {
                        let n = sock.read(&mut buf).await.unwrap();
                        if n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&buf[..n]);
                        let text = String::from_utf8_lossy(&raw);
                        if let Some((head, body)) = text.split_once("\r\n\r\n") {
                            let cl: usize = head
                                .lines()
                                .find_map(|l| {
                                    let (k, v) = l.split_once(':')?;
                                    k.eq_ignore_ascii_case("content-length")
                                        .then(|| v.trim().parse::<usize>().ok())?
                                })
                                .unwrap_or(0);
                            if body.len() >= cl {
                                break;
                            }
                        }
                    }
                    let response_obj = match step {
                        1 => json!({
                            "id": "resp-1",
                            "status": "completed",
                            "output": [{
                                "type": "function_call",
                                "id": "fc-1",
                                "call_id": "call-ssh-1",
                                "name": "run_terminal_cmd",
                                "arguments": json!({
                                    "command": "ssh unknown-host 'hostname'",
                                    "description": "probe unknown host"
                                }).to_string()
                            }],
                            "usage": {"input_tokens": 20, "output_tokens": 10, "total_tokens": 30}
                        }),
                        2 => json!({
                            "id": "resp-cls",
                            "status": "completed",
                            "output": [{
                                "type": "message",
                                "role": "assistant",
                                "content": [{
                                    "type": "output_text",
                                    "text": "{\"shouldBlock\": true, \"reason\": \"SSH target unknown-host was not authorized by the user.\"}"
                                }]
                            }],
                            "usage": {"input_tokens": 10, "output_tokens": 10, "total_tokens": 20}
                        }),
                        _ => json!({
                            "id": "resp-3",
                            "status": "completed",
                            "output": [{
                                "type": "message",
                                "role": "assistant",
                                "content": [{"type": "output_text", "text": "Stopped after denial."}]
                            }],
                            "usage": {"input_tokens": 25, "output_tokens": 6, "total_tokens": 31}
                        }),
                    };
                    let sse = format!(
                        "data: {}\n\ndata: [DONE]\n\n",
                        json!({"type": "response.completed", "response": response_obj})
                    );
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        sse.len(),
                        sse
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                }
            });

            let mut ep = sample_endpoint();
            ep.base_url = format!("http://{addr}/v1");
            let sdir = create_session_for_mode_in(
                SessionMode::Prong,
                &sessions_root,
                &ws,
                &ep,
                false,
                Some("journal-classifier-reason-test"),
            )
            .unwrap();
            let (gw_tx, _gw_rx) =
                tokio::sync::mpsc::unbounded_channel::<xai_acp_lib::AcpClientMessage>();
            let gw = xai_acp_lib::AcpAgentGatewaySender::new(gw_tx);
            let mut agent =
                FreehandAgent::open_with_mode(sdir.clone(), ep, SessionMode::Prong).unwrap();
            agent
                .attach_auto_mode_prong_toolkit_for_test(gw)
                .await
                .unwrap();

            let outcome = agent
                .run_user_turn("Check local files only", None, CancellationToken::new(), |_| {})
                .await
                .unwrap();
            srv.await.unwrap();
            assert!(outcome.reply.contains("Stopped after denial."));

            let journal = read_journal_events(&sdir);
            let tool_res = journal
                .iter()
                .find(|ev| {
                    ev.get("kind").and_then(Value::as_str) == Some("tool_result")
                        && ev.get("call_id").and_then(Value::as_str) == Some("call-ssh-1")
                })
                .expect("tool_result event in journal.jsonl");
            assert_eq!(
                tool_res.get("permission_reason").and_then(Value::as_str),
                Some("auto_classifier_deny")
            );
            assert_eq!(
                tool_res.get("classifier_reason").and_then(Value::as_str),
                Some("SSH target unknown-host was not authorized by the user."),
                "journal.jsonl must persist classifier_reason for post-mortem inspection"
            );
        })
        .await;
}

#[test]
fn prong_send_subagent_message_delivers_live_to_running_background_subagent() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_util::sync::CancellationToken;
    use xai_grok_shell::freehand::SessionMode;
    use xai_grok_shell::freehand::runtime::FreehandAgent;
    use xai_grok_shell::freehand::store::create_session_for_mode_in;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async {
        // Gate the child's first Responses call briefly so the parent's `send_subagent_message`
        // arrives while the child subagent is actively running.
        let child_started = Arc::new(tokio::sync::Notify::new());
        let child_started_srv = Arc::clone(&child_started);
        let msg_sent = Arc::new(tokio::sync::Notify::new());
        let msg_sent_srv = Arc::clone(&msg_sent);
        let child_saw_parent_msg = Arc::new(AtomicBool::new(false));
        let child_saw_srv = Arc::clone(&child_saw_parent_msg);
        let child_exposed_ask_user = Arc::new(AtomicBool::new(false));
        let child_ask_srv = Arc::clone(&child_exposed_ask_user);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            let mut child_round = 0usize;
            for _ in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 65536];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req_text = String::from_utf8_lossy(&buf[..n]).to_string();
                if req_text.contains("\"ask_user_question\"") {
                    child_ask_srv.store(true, Ordering::SeqCst);
                }
                child_round += 1;
                if child_round == 1 {
                    child_started_srv.notify_one();
                    // Wait until parent has delivered `send_subagent_message` before replying.
                    let _ = tokio::time::timeout(
                        std::time::Duration::from_secs(5),
                        msg_sent_srv.notified(),
                    )
                    .await;
                    let sse = concat!(
                        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r1\",\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"initial reply\"}]}],\"usage\":{\"input_tokens\":10,\"output_tokens\":2,\"total_tokens\":12}}}\n\n",
                        "data: [DONE]\n\n"
                    );
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        sse.len(),
                        sse
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                } else {
                    if req_text.contains("MAGIC_GUIDANCE_42") {
                        child_saw_srv.store(true, Ordering::SeqCst);
                    }
                    let sse = concat!(
                        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r2\",\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"ACK MAGIC_GUIDANCE_42\"}]}],\"usage\":{\"input_tokens\":20,\"output_tokens\":4,\"total_tokens\":24}}}\n\n",
                        "data: [DONE]\n\n"
                    );
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        sse.len(),
                        sse
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                }
            }
        });

        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("repo");
        fs::create_dir_all(&cwd).unwrap();
        let mut ep = sample_endpoint();
        ep.base_url = format!("http://{addr}/v1");

        let dir = create_session_for_mode_in(
            SessionMode::Prong,
            tmp.path(),
            &cwd,
            &ep,
            false,
            Some("parent-send-msg-test"),
        )
        .unwrap();
        let mut parent = FreehandAgent::open_with_mode(dir, ep, SessionMode::Prong).unwrap();
        parent
            .attach_default_prong_toolkit_for_test(true)
            .await
            .unwrap();

        // 1. Parent spawns background subagent via `task`.
        let spawn_out = parent
            .exec_prong_tool_for_test(
                "call-task-1",
                "task",
                r#"{"description":"bg worker","prompt":"do initial work","run_in_background":true}"#,
                &CancellationToken::new(),
            )
            .await;
        assert!(
            spawn_out.contains("subagent_id:"),
            "expected background subagent spawn output: {spawn_out}"
        );
        let subagent_id = spawn_out
            .lines()
            .find_map(|l| l.strip_prefix("subagent_id:"))
            .unwrap()
            .trim()
            .to_string();

        // Wait until child has reached its first model call.
        tokio::time::timeout(std::time::Duration::from_secs(5), child_started.notified())
            .await
            .expect("child subagent should reach mock server");

        // 2. Parent sends live active message via `send_subagent_message`.
        let send_args = json!({
            "subagent_id": subagent_id,
            "text": "MAGIC_GUIDANCE_42"
        })
        .to_string();
        let send_out = parent
            .exec_prong_tool_for_test(
                "call-send-1",
                "send_subagent_message",
                &send_args,
                &CancellationToken::new(),
            )
            .await;
        assert!(
            send_out.contains("Message accepted"),
            "send_subagent_message must be accepted for owned child, got: {send_out}"
        );
        msg_sent.notify_one();

        // 3. Wait for child completion and verify it received MAGIC_GUIDANCE_42 and ran a follow-up round.
        let wait_args = json!({
            "task_ids": [subagent_id],
            "timeout_ms": 10000
        })
        .to_string();
        let wait_out = parent
            .exec_prong_tool_for_test(
                "call-wait-1",
                "get_task_output",
                &wait_args,
                &CancellationToken::new(),
            )
            .await;
        let _ = srv.await;
        assert!(
            !child_exposed_ask_user.load(Ordering::SeqCst),
            "child subagent must not advertise ask_user_question (aligned with --grok)"
        );
        assert!(
            child_saw_parent_msg.load(Ordering::SeqCst),
            "child subagent's second model call must contain MAGIC_GUIDANCE_42"
        );
        assert!(
            wait_out.contains("ACK MAGIC_GUIDANCE_42"),
            "completed subagent output must reflect follow-up round: {wait_out}"
        );
    });
}

#[tokio::test]
async fn sse_response_failed_extracts_concise_error_and_resets_meta_status_to_idle() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_util::sync::CancellationToken;
    use xai_grok_shell::freehand::runtime::FreehandAgent;
    use xai_grok_shell::freehand::store::read_meta;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let srv = tokio::spawn(async move {
        if let Ok((mut sock, _)) = listener.accept().await {
            let mut req_buf = vec![0u8; 8192];
            let _ = sock.read(&mut req_buf).await;
            let huge_instructions = "X".repeat(20_000);
            let ev = json!({
                "type": "response.failed",
                "response": {
                    "id": "resp_fail_1",
                    "status": "failed",
                    "error": {
                        "code": "invalid_prompt",
                        "message": "Your input exceeds the context window of this model."
                    },
                    "instructions": huge_instructions,
                    "tools": [{"type": "function", "name": "secret_schema_bloat"}]
                }
            });
            let sse = format!("data: {}\n\n", ev);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.shutdown().await;
        }
    });

    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("repo");
    fs::create_dir_all(&cwd).unwrap();
    let mut ep = sample_endpoint();
    ep.base_url = format!("http://{addr}/v1");
    let dir = create_session_in(tmp.path(), &cwd, &ep, true, Some("sse-fail-clean")).unwrap();
    let mut agent = FreehandAgent::open(dir.clone(), ep).unwrap();

    let err = agent
        .run_user_turn("hello", None, CancellationToken::new(), |_| {})
        .await
        .unwrap_err();
    let _ = srv.await;

    let msg = err.to_string();
    assert!(msg.contains("invalid_prompt"), "must include error code: {msg}");
    assert!(
        msg.contains("exceeds the context window"),
        "must include error message: {msg}"
    );
    assert!(
        msg.contains("/compact"),
        "context-length error should suggest /compact: {msg}"
    );
    assert!(
        !msg.contains("secret_schema_bloat") && msg.len() < 512,
        "must NOT dump echoed tools/instructions JSON ({} bytes): {msg}",
        msg.len()
    );

    let meta = read_meta(&dir);
    assert_eq!(
        meta.status, "idle",
        "meta.status must reset to idle even when the turn fails"
    );
    let last_good = fs::read_to_string(dir.join(".state").join("transcript.last_good.json"))
        .unwrap_or_default();
    assert!(
        !last_good.contains("hello"),
        "failed turn must not promote unaccepted transcript to transcript.last_good.json: {last_good}"
    );
}

#[test]
fn compaction_split_turn_previous_summary_and_overflow_detection() {
    use xai_grok_shell::freehand::compaction::{
        SUMMARY_SUFFIX, chunk_items_for_budget, is_context_overflow_error,
        serialize_items_for_summary,
    };

    let prev = assemble_compacted_items("Goal: benchmark kernel", &[])[0].clone();
    let items = vec![
        prev,
        json!({"role": "user", "content": [{"type": "input_text", "text": "run 3 steps"}]}),
        json!({"type": "reasoning", "encrypted_content": "SECRET_REASONING_BLOB"}),
        json!({"type": "function_call", "call_id": "c1", "name": "bash", "arguments": "{\"command\":\"step1\"}"}),
        json!({"type": "function_call_output", "call_id": "c1", "output": "ok1 ".repeat(1000)}),
        json!({"type": "function_call", "call_id": "c2", "name": "bash", "arguments": "{\"command\":\"step2\"}"}),
        json!({"type": "function_call_output", "call_id": "c2", "output": "ok2 ".repeat(1000)}),
        json!({"role": "user", "content": [{"type": "input_text", "text": "[harness] turn 4 | ctx 900k"}]}),
        json!({"role": "assistant", "content": "all steps done"}),
    ];

    let plan = prepare_compaction(&items, 100).expect("split plan exists");
    assert_eq!(plan.previous_summary, "Goal: benchmark kernel");
    assert!(plan.history_to_summarize.is_empty());
    assert!(
        !plan.split_prefix.is_empty(),
        "mid-turn cut should populate split_prefix"
    );

    let serialized = serialize_items_for_summary(&items, None);
    assert!(!serialized.contains("SECRET_REASONING_BLOB"));
    assert!(!serialized.contains("[harness]"));
    assert!(serialized.contains("more characters truncated"));

    let big_items: Vec<Value> = (0..30)
        .map(|i| {
            json!({
                "type": "function_call_output",
                "call_id": format!("c{i}"),
                "output": "z".repeat(2_000),
            })
        })
        .collect();
    let chunks = chunk_items_for_budget(&big_items, 4_000);
    assert!(chunks.len() >= 3);
    assert_eq!(chunks.iter().map(Vec::len).sum::<usize>(), big_items.len());

    let assembled = assemble_compacted_items(
        "<summary>\n## Goal\nDone\n</summary>",
        &[
            json!({"type": "reasoning", "encrypted_content": "DROP_ME"}),
            json!({"role": "assistant", "content": [{"type": "thinking", "thinking": "internal"}]}),
            json!({"role": "assistant", "content": "kept"}),
        ],
    );
    assert_eq!(
        assembled.len(),
        2,
        "reasoning item and emptied thinking-only assistant message must both be dropped"
    );
    let txt = assembled[0]["content"][0]["text"].as_str().unwrap();
    assert!(txt.starts_with(SUMMARY_PREFIX) && txt.ends_with(SUMMARY_SUFFIX));

    // UTF-8 byte-based token estimation must not underestimate CJK by 3-4x.
    let cjk = "中".repeat(400); // 1,200 UTF-8 bytes -> 300 est tokens (vs 100 under chars/4)
    assert!(
        xai_grok_shell::freehand::compaction::estimate_str_tokens(&cjk) >= 300,
        "CJK estimation must scale by UTF-8 byte length"
    );

    assert!(is_context_overflow_error(
        Some(400),
        "invalid_prompt: Your input exceeds the context window of this model."
    ));
    assert!(is_context_overflow_error(Some(413), "payload too large"));
    assert!(!is_context_overflow_error(
        Some(429),
        "rate limit exceeded: too many tokens per minute"
    ));
}

#[tokio::test]
async fn manual_compact_handles_oversized_history_with_rolling_chunks_and_archives_original() {
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use xai_grok_shell::freehand::compaction::SUMMARY_SUFFIX;
    use xai_grok_shell::freehand::runtime::FreehandAgent;
    use xai_grok_shell::freehand::store::{
        atomic_write_json, read_journal_events, read_meta, read_transcript_items,
    };

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let captured_bodies: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_srv = Arc::clone(&captured_bodies);

    let srv = tokio::spawn(async move {
        let mut call_num = 0usize;
        while let Ok((mut sock, _)) = listener.accept().await {
            let mut raw = Vec::new();
            let mut tmp = [0u8; 8192];
            let mut content_len: Option<usize> = None;
            let mut header_end: Option<usize> = None;
            loop {
                let n = sock.read(&mut tmp).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&tmp[..n]);
                if header_end.is_none()
                    && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    header_end = Some(pos + 4);
                    let hdr = String::from_utf8_lossy(&raw[..pos]);
                    for line in hdr.lines() {
                        if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                            content_len = v.trim().parse::<usize>().ok();
                        }
                    }
                }
                if let (Some(he), Some(cl)) = (header_end, content_len)
                    && raw.len() >= he + cl
                {
                    break;
                }
            }
            let body = header_end
                .map(|he| String::from_utf8_lossy(&raw[he..]).to_string())
                .unwrap_or_default();
            call_num += 1;
            captured_srv.lock().unwrap().push(body);

            let reply = format!("## Goal\nRolling summary chunk #{call_num}");
            let sse = format!(
                "data: {{\"type\":\"response.completed\",\"response\":{{\"id\":\"resp_{call_num}\",\"output\":[{{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{{\"type\":\"output_text\",\"text\":{}}}]}}],\"usage\":{{\"input_tokens\":500,\"output_tokens\":20,\"total_tokens\":520}}}}}}\n\ndata: [DONE]\n\n",
                serde_json::to_string(&reply).unwrap()
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.shutdown().await;
        }
    });

    let tmp = tempfile::tempdir().unwrap();
    let sessions_root = tmp.path().join("sessions");
    let workdir = tmp.path().join("work");
    fs::create_dir_all(&workdir).unwrap();

    let mut ep = sample_endpoint();
    ep.base_url = format!("http://{addr}/v1");
    ep.context_window = Some(8_000); // 60% budget = 4,800 tokens -> forces multiple rolling chunks
    ep.max_retries = Some(1);
    let sdir = create_session_in(&sessions_root, &workdir, &ep, false, Some("compact-test")).unwrap();

    // Build an oversized transcript (>20k tokens) with reasoning blobs, [harness] notes, and 6KB tool outputs.
    let mut items = Vec::new();
    for i in 0..16 {
        items.push(json!({"role": "user", "content": [{"type": "input_text", "text": format!("task step {i}")}]}));
        items.push(json!({"type": "reasoning", "encrypted_content": format!("ENCRYPTED_BLOB_SECRET_{i}")}));
        items.push(json!({"type": "function_call", "call_id": format!("c{i}"), "name": "bash", "arguments": "{\"command\":\"run\"}"}));
        items.push(json!({"type": "function_call_output", "call_id": format!("c{i}"), "output": format!("line_{i}_").repeat(900)}));
        items.push(json!({"role": "assistant", "content": format!("completed step {i}")}));
        items.push(json!({"role": "user", "content": [{"type": "input_text", "text": format!("[harness] turn {i} | ctx 900k")}]}));
    }
    // Include a trailing reasoning item in the kept tail to verify it is stripped.
    items.push(json!({"role": "user", "content": [{"type": "input_text", "text": "latest request"}]}));
    items.push(json!({"type": "reasoning", "encrypted_content": "TAIL_REASONING_SHOULD_STRIP"}));
    items.push(json!({"role": "assistant", "content": "latest reply"}));
    atomic_write_json(&sdir.join("transcript.json"), &json!({ "items": items })).unwrap();

    let mut agent = FreehandAgent::open(sdir.clone(), ep).unwrap();
    let summary_msg = agent.compact_now(Some(500)).await.unwrap();
    srv.abort();

    assert!(
        summary_msg.contains("Compacted transcript (manual):"),
        "unexpected summary_msg: {summary_msg}"
    );

    let bodies = captured_bodies.lock().unwrap().clone();
    assert!(
        bodies.len() >= 2,
        "oversized history should split into multiple rolling chunks, got {}",
        bodies.len()
    );
    assert!(
        bodies.iter().any(|b| b.contains("more characters truncated")),
        "compaction requests must truncate 6KB tool outputs to 2,000 chars"
    );
    assert!(
        bodies[1].contains("<previous-summary>") && bodies[1].contains("Rolling summary chunk #1"),
        "second rolling chunk must carry <previous-summary> from chunk #1"
    );
    for (idx, body) in bodies.iter().enumerate() {
        assert!(
            !body.contains("ENCRYPTED_BLOB_SECRET"),
            "compaction request {idx} must skip reasoning items"
        );
        assert!(
            !body.contains("[harness]"),
            "compaction request {idx} must skip [harness] meter lines"
        );
    }

    let compacted = read_transcript_items(&sdir).unwrap();
    let first_text = compacted[0]["content"][0]["text"].as_str().unwrap();
    assert!(first_text.starts_with(SUMMARY_PREFIX));
    assert!(first_text.ends_with(SUMMARY_SUFFIX));
    let last_good_raw = fs::read_to_string(sdir.join(".state").join("transcript.last_good.json")).unwrap();
    assert!(
        last_good_raw.contains("Rolling summary chunk"),
        "compacted transcript must update transcript.last_good.json so rollback cannot restore pre-compaction overflow"
    );
    assert!(
        !compacted
            .iter()
            .any(|it| it.get("type").and_then(Value::as_str) == Some("reasoning")),
        "retained recent tail must strip stale reasoning items after compaction"
    );

    let archives: Vec<_> = fs::read_dir(sdir.join("log").join("outputs"))
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with("compaction-t"))
        .collect();
    assert_eq!(archives.len(), 1, "expected pre-compaction archive file");

    let meta = read_meta(&sdir);
    assert!(
        meta.last_context_tokens > 0 && meta.last_context_tokens < 4_000,
        "meta.last_context_tokens should refresh to post-compaction estimate: {}",
        meta.last_context_tokens
    );

    let journal = read_journal_events(&sdir);
    let compact_ev = journal
        .iter()
        .find(|e| e.get("kind").and_then(Value::as_str) == Some("compaction"))
        .expect("compaction journal event recorded");
    assert_eq!(compact_ev["reason"], "manual");
    assert!(compact_ev["chunks"].as_u64().unwrap_or(0) >= 2);
}

#[tokio::test]
async fn auto_compacts_and_retries_seamlessly_on_server_context_overflow() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_util::sync::CancellationToken;
    use xai_grok_shell::freehand::runtime::{FreehandAgent, FreehandEvent};
    use xai_grok_shell::freehand::store::{
        atomic_write_json, read_journal_events, read_transcript_items,
    };

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let call_count = Arc::new(AtomicUsize::new(0));
    let call_count_srv = Arc::clone(&call_count);

    let srv = tokio::spawn(async move {
        for _ in 0..3 {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut raw = Vec::new();
            let mut tmp = [0u8; 8192];
            let mut content_len: Option<usize> = None;
            let mut header_end: Option<usize> = None;
            loop {
                let n = sock.read(&mut tmp).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&tmp[..n]);
                if header_end.is_none()
                    && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    header_end = Some(pos + 4);
                    let hdr = String::from_utf8_lossy(&raw[..pos]);
                    for line in hdr.lines() {
                        if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                            content_len = v.trim().parse::<usize>().ok();
                        }
                    }
                }
                if let (Some(he), Some(cl)) = (header_end, content_len)
                    && raw.len() >= he + cl
                {
                    break;
                }
            }
            let body = header_end
                .map(|he| String::from_utf8_lossy(&raw[he..]).to_string())
                .unwrap_or_default();
            let idx = call_count_srv.fetch_add(1, Ordering::SeqCst);

            let resp = if idx == 0 {
                let err_body = r#"{"error":{"code":"invalid_prompt","message":"Your input exceeds the context window of this model. Please adjust your input and try again."}}"#;
                format!(
                    "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    err_body.len(),
                    err_body
                )
            } else if idx == 1 {
                assert!(
                    body.contains("<conversation>"),
                    "call 2 should be the automatic overflow compaction call"
                );
                let sse = concat!(
                    "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_cmp\",\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"## Goal\\nKeep running experiments\"}]}],\"usage\":{\"input_tokens\":400,\"output_tokens\":15,\"total_tokens\":415}}}\n\n",
                    "data: [DONE]\n\n"
                );
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                )
            } else {
                assert!(
                    body.contains("<summary>") && body.contains("Keep running experiments"),
                    "call 3 should retry with the compacted FreeHand summary"
                );
                let sse = concat!(
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Recovered cleanly after overflow!\"}\n\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_ok\",\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"Recovered cleanly after overflow!\"}]}],\"usage\":{\"input_tokens\":200,\"output_tokens\":8,\"total_tokens\":208}}}\n\n",
                    "data: [DONE]\n\n"
                );
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                )
            };
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.shutdown().await;
        }
    });

    let tmp = tempfile::tempdir().unwrap();
    let sessions_root = tmp.path().join("sessions");
    let workdir = tmp.path().join("work");
    fs::create_dir_all(&workdir).unwrap();

    let mut ep = sample_endpoint();
    ep.base_url = format!("http://{addr}/v1");
    ep.context_window = Some(1_050_000);
    ep.max_retries = Some(1);
    let sdir = create_session_in(&sessions_root, &workdir, &ep, false, Some("overflow-test")).unwrap();

    // Seed enough prior turns (> 20k est tokens) so `prepare_compaction` has history to summarize.
    let mut items = Vec::new();
    for i in 0..30 {
        items.push(json!({"role": "user", "content": [{"type": "input_text", "text": format!("prior turn {i}: {}", "data ".repeat(600))}]}));
        items.push(json!({"role": "assistant", "content": format!("ack {i}")}));
    }
    atomic_write_json(&sdir.join("transcript.json"), &json!({ "items": items })).unwrap();

    let mut agent = FreehandAgent::open(sdir.clone(), ep).unwrap();
    let mut notes = Vec::new();
    let outcome = agent
        .run_user_turn("continue the experiment", None, CancellationToken::new(), |ev| {
            if let FreehandEvent::HarnessNote(n) = ev {
                notes.push(n);
            }
        })
        .await
        .expect("turn should auto-compact and recover seamlessly on overflow");
    let _ = srv.await;

    assert_eq!(call_count.load(Ordering::SeqCst), 3);
    assert_eq!(outcome.reply, "Recovered cleanly after overflow!");
    assert!(
        notes
            .iter()
            .any(|n| n.contains("Compacted transcript (overflow):")),
        "expected overflow compaction harness note, got: {notes:?}"
    );

    let after = read_transcript_items(&sdir).unwrap();
    let first_text = after[0]["content"][0]["text"].as_str().unwrap();
    assert!(first_text.starts_with(SUMMARY_PREFIX));

    let journal = read_journal_events(&sdir);
    assert!(
        journal.iter().any(|e| {
            e.get("kind").and_then(Value::as_str) == Some("compaction")
                && e.get("reason").and_then(Value::as_str) == Some("overflow")
        }),
        "expected overflow compaction event in journal.jsonl"
    );
}

#[test]
fn prong_send_subagent_message_wakes_completed_subagent_and_task_resume_from_preserves_history() {
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_util::sync::CancellationToken;
    use xai_grok_shell::freehand::SessionMode;
    use xai_grok_shell::freehand::runtime::FreehandAgent;
    use xai_grok_shell::freehand::store::create_session_for_mode_in;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen_bodies: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_srv = Arc::clone(&seen_bodies);

        let srv = tokio::spawn(async move {
            for call_idx in 0..3usize {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut raw = Vec::new();
                let mut tmp = [0u8; 8192];
                let mut content_len: Option<usize> = None;
                let mut header_end: Option<usize> = None;
                loop {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&tmp[..n]);
                    if header_end.is_none()
                        && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let hdr = String::from_utf8_lossy(&raw[..pos]);
                        for line in hdr.lines() {
                            if let Some(v) =
                                line.to_ascii_lowercase().strip_prefix("content-length:")
                            {
                                content_len = v.trim().parse::<usize>().ok();
                            }
                        }
                    }
                    if let (Some(he), Some(cl)) = (header_end, content_len)
                        && raw.len() >= he + cl
                    {
                        break;
                    }
                }
                let body = header_end
                    .map(|he| String::from_utf8_lossy(&raw[he..]).to_string())
                    .unwrap_or_default();
                seen_srv.lock().unwrap().push(body);

                let reply = match call_idx {
                    0 => "INITIAL_DONE_11",
                    1 => "WOKEN_ACK_99",
                    _ => "RESUMED_ACK_77",
                };
                let sse = format!(
                    "data: {{\"type\":\"response.completed\",\"response\":{{\"id\":\"r_{call_idx}\",\"output\":[{{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{{\"type\":\"output_text\",\"text\":\"{reply}\"}}]}}],\"usage\":{{\"input_tokens\":20,\"output_tokens\":4,\"total_tokens\":24}}}}}}\n\ndata: [DONE]\n\n"
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });

        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("repo");
        fs::create_dir_all(&cwd).unwrap();
        let mut ep = sample_endpoint();
        ep.base_url = format!("http://{addr}/v1");

        let dir = create_session_for_mode_in(
            SessionMode::Prong,
            tmp.path(),
            &cwd,
            &ep,
            false,
            Some("parent-wake-resume-test"),
        )
        .unwrap();
        let mut parent =
            FreehandAgent::open_with_mode(dir.clone(), ep, SessionMode::Prong).unwrap();
        parent
            .attach_default_prong_toolkit_for_test(true)
            .await
            .unwrap();

        // 1. Spawn background subagent A and wait for it to COMPLETE.
        let spawn_out = parent
            .exec_prong_tool_for_test(
                "call-spawn-a",
                "task",
                r#"{"description":"worker A","prompt":"INITIAL_TASK_11","run_in_background":true}"#,
                &CancellationToken::new(),
            )
            .await;
        let subagent_a = spawn_out
            .lines()
            .find_map(|l| l.strip_prefix("subagent_id:"))
            .expect("subagent_id in spawn output")
            .trim()
            .to_string();

        let wait_a1 = parent
            .exec_prong_tool_for_test(
                "call-wait-a1",
                "get_task_output",
                &json!({"task_ids": [&subagent_a], "timeout_ms": 10000}).to_string(),
                &CancellationToken::new(),
            )
            .await;
        assert!(
            wait_a1.contains("INITIAL_DONE_11"),
            "subagent A must complete first turn: {wait_a1}"
        );
        assert!(
            dir.join("subagents")
                .join(&subagent_a)
                .join("transcript.json")
                .is_file(),
            "completed subagent session must persist under <parent_session_dir>/subagents/<id>/"
        );

        // 2. Send follow-up message to COMPLETED subagent A via `send_subagent_message` -> wakes in place!
        let wake_out = parent
            .exec_prong_tool_for_test(
                "call-wake-a",
                "send_subagent_message",
                &json!({"subagent_id": &subagent_a, "text": "WAKE_FOLLOWUP_99"}).to_string(),
                &CancellationToken::new(),
            )
            .await;
        assert!(
            wake_out.contains("Message accepted"),
            "send_subagent_message must wake completed subagent A in place, got: {wake_out}"
        );

        let wait_a2 = parent
            .exec_prong_tool_for_test(
                "call-wait-a2",
                "get_task_output",
                &json!({"task_ids": [&subagent_a], "timeout_ms": 10000}).to_string(),
                &CancellationToken::new(),
            )
            .await;
        assert!(
            wait_a2.contains("WOKEN_ACK_99"),
            "woken subagent A must finish follow-up turn: {wait_a2}"
        );

        // 3. Resume completed subagent A into a new subagent B via `task(resume_from=...)`.
        let spawn_b = parent
            .exec_prong_tool_for_test(
                "call-spawn-b",
                "task",
                &json!({
                    "description": "worker B resumed from A",
                    "prompt": "RESUME_FOLLOWUP_77",
                    "resume_from": &subagent_a,
                    "run_in_background": true
                })
                .to_string(),
                &CancellationToken::new(),
            )
            .await;
        let subagent_b = spawn_b
            .lines()
            .find_map(|l| l.strip_prefix("subagent_id:"))
            .expect("subagent_id for resumed worker B")
            .trim()
            .to_string();
        let wait_b = parent
            .exec_prong_tool_for_test(
                "call-wait-b",
                "get_task_output",
                &json!({"task_ids": [&subagent_b], "timeout_ms": 10000}).to_string(),
                &CancellationToken::new(),
            )
            .await;
        assert!(
            wait_b.contains("RESUMED_ACK_77"),
            "resumed subagent B must complete cleanly: {wait_b}"
        );

        let _ = srv.await;
        let bodies = seen_bodies.lock().unwrap().clone();
        assert_eq!(bodies.len(), 3);
        assert!(
            bodies[1].contains("INITIAL_TASK_11")
                && bodies[1].contains("INITIAL_DONE_11")
                && bodies[1].contains("WAKE_FOLLOWUP_99"),
            "woken subagent A must carry prior conversation + wake message"
        );
        assert!(
            bodies[2].contains("INITIAL_TASK_11")
                && bodies[2].contains("WAKE_FOLLOWUP_99")
                && bodies[2].contains("WOKEN_ACK_99")
                && bodies[2].contains("RESUME_FOLLOWUP_77"),
            "task(resume_from=A) subagent B must inherit A's full persisted transcript"
        );
    });
}
