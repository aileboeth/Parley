#![cfg(windows)]

use serde_json::{json, Value};
use tempfile::TempDir;

use parley_core::git_ops::run_git;
use parley_core::{ParleyConfig, ParleyEngine};
use parley_ipc::{pipe_name_for_home, start_named_pipe_server, IpcClient};

#[tokio::test]
async fn named_pipe_ipc_roundtrip_health_settings_and_repos() {
    let tmp = TempDir::new().unwrap();
    let parley_home = tmp.path().join("parley-home");
    let repo_dir = tmp.path().join("demo-repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "-b", "main"], true).unwrap();
    run_git(&repo_dir, &["config", "user.name", "IPC Test"], true).unwrap();
    run_git(&repo_dir, &["config", "user.email", "ipc@parley.local"], true).unwrap();
    std::fs::write(repo_dir.join("README.md"), "# Demo\n").unwrap();
    run_git(&repo_dir, &["add", "-A"], true).unwrap();
    run_git(&repo_dir, &["commit", "-m", "init"], true).unwrap();

    let cfg = ParleyConfig::new(parley_home.clone());
    let engine = ParleyEngine::open(cfg).unwrap();
    let pipe = pipe_name_for_home(&parley_home);

    let server = start_named_pipe_server(engine.clone(), pipe.clone()).unwrap();
    let client = IpcClient::new(pipe);

    // 1. Health check
    let health = client.call("health", Value::Null).await.unwrap();
    assert_eq!(health["ok"], true);
    assert_eq!(health["active_jobs"], 0);

    // 2. Register repo & query tracked files
    let reg = client
        .call(
            "repos.register",
            json!({ "path": repo_dir.to_string_lossy(), "name": "DemoRepo" }),
        )
        .await
        .unwrap();
    let repo_id = reg["repo_id"].as_str().unwrap().to_string();
    assert_eq!(reg["name"], "DemoRepo");

    let files = client
        .call("repos.files", json!({ "repo_id": repo_id, "q": "read" }))
        .await
        .unwrap();
    assert_eq!(files["count"], 1);
    assert_eq!(files["files"][0], "README.md");

    // 3. Settings update persisted to config.toml
    let updated = client
        .call(
            "settings.update",
            json!({ "minimize_to_tray": false, "global_hotkey": "Ctrl+Alt+P" }),
        )
        .await
        .unwrap();
    assert_eq!(updated["minimize_to_tray"], false);
    assert_eq!(updated["global_hotkey"], "Ctrl+Alt+P");

    // 4. Concurrent client calls succeed without pipe-busy failure
    let c1 = client.clone();
    let c2 = client.clone();
    let c3 = client.clone();
    let (r1, r2, r3) = tokio::join!(
        c1.call("health", Value::Null),
        c2.call("repos.list", Value::Null),
        c3.call("settings.get", Value::Null),
    );
    assert_eq!(r1.unwrap()["ok"], true);
    assert_eq!(r2.unwrap()["repos"].as_array().unwrap().len(), 1);
    assert_eq!(r3.unwrap()["global_hotkey"], "Ctrl+Alt+P");

    server.shutdown().await;
    engine.shutdown().await;
}

#[tokio::test]
async fn app_show_reaches_the_desktop_hook() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use parley_ipc::{start_named_pipe_server_with_hook, AppCommandHook};

    let tmp = TempDir::new().unwrap();
    let parley_home = tmp.path().join("parley-home");
    let engine = ParleyEngine::open(ParleyConfig::new(parley_home.clone())).unwrap();
    let pipe = pipe_name_for_home(&parley_home);

    let shows = Arc::new(AtomicUsize::new(0));
    let counter = shows.clone();
    let hook: AppCommandHook = Arc::new(move |cmd: &str| {
        if cmd == "show" {
            counter.fetch_add(1, Ordering::SeqCst);
            true
        } else {
            false
        }
    });
    let server = start_named_pipe_server_with_hook(engine.clone(), pipe.clone(), Some(hook)).unwrap();
    let client = IpcClient::new(pipe.clone());
    let res = client.call("app.show", Value::Null).await.unwrap();
    assert_eq!(res["shown"], true);
    assert_eq!(shows.load(Ordering::SeqCst), 1);
    server.shutdown().await;

    // A headless server (no hook) answers with an error instead of pretending.
    let headless_pipe = format!("{pipe}-headless");
    let server = start_named_pipe_server(engine.clone(), headless_pipe.clone()).unwrap();
    assert!(IpcClient::new(headless_pipe)
        .call("app.show", Value::Null)
        .await
        .is_err());
    server.shutdown().await;
    engine.shutdown().await;
}

#[tokio::test]
async fn named_pipe_ipc_rooms_lifecycle_roundtrip() {
    let tmp = TempDir::new().unwrap();
    let parley_home = tmp.path().join("parley-home");
    let engine = ParleyEngine::open(ParleyConfig::new(parley_home.clone())).unwrap();
    let pipe = pipe_name_for_home(&parley_home);

    let server = start_named_pipe_server(engine.clone(), pipe.clone()).unwrap();
    let client = IpcClient::new(pipe);

    // 1. Create pure-discussion room
    let created = client
        .call(
            "rooms.create",
            json!({
                "title": "IPC Group Room",
                "auto_chat_enabled": true,
                "auto_chat_max_rounds": 4
            }),
        )
        .await
        .unwrap();
    let rid = created["room"]["room_id"].as_str().unwrap().to_string();
    assert_eq!(created["room"]["title"], "IPC Group Room");
    assert_eq!(created["room"]["auto_chat_enabled"], true);
    assert_eq!(created["room"]["auto_chat_max_rounds"], 4);
    assert_eq!(created["members"].as_array().unwrap().len(), 3);

    // 2. List & get room
    let listed = client.call("rooms.list", Value::Null).await.unwrap();
    assert_eq!(listed["rooms"].as_array().unwrap().len(), 1);
    let detail = client
        .call("rooms.get", json!({ "room_id": rid }))
        .await
        .unwrap();
    assert_eq!(detail["room"]["room_id"], rid);

    // 3. Update room & member
    let updated = client
        .call(
            "rooms.update",
            json!({ "room_id": rid, "title": "Renamed Room", "auto_chat_enabled": false }),
        )
        .await
        .unwrap();
    assert_eq!(updated["title"], "Renamed Room");
    assert_eq!(updated["auto_chat_enabled"], false);

    let member = client
        .call(
            "rooms.member.update",
            json!({ "room_id": rid, "vendor": "agy", "enabled": false }),
        )
        .await
        .unwrap();
    assert_eq!(member["enabled"], false);

    // 4. Delete room
    let deleted = client
        .call("rooms.delete", json!({ "room_id": rid }))
        .await
        .unwrap();
    assert_eq!(deleted["deleted"], true);

    let listed_after = client.call("rooms.list", Value::Null).await.unwrap();
    assert_eq!(listed_after["rooms"].as_array().unwrap().len(), 0);

    server.shutdown().await;
    engine.shutdown().await;
}

#[tokio::test]
async fn named_pipe_ipc_phase_a_room_fields_update_and_compact() {
    use parley_core::rooms::storage::RoomMemberUpdateFields;
    use parley_core::Vendor;

    let tmp = TempDir::new().unwrap();
    let parley_home = tmp.path().join("parley-home");
    let repo_dir = tmp.path().join("room-repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "-b", "main"], true).unwrap();
    run_git(&repo_dir, &["config", "user.name", "IPC Test"], true).unwrap();
    run_git(&repo_dir, &["config", "user.email", "ipc@parley.local"], true).unwrap();
    std::fs::write(repo_dir.join("README.md"), "# Room Repo\n").unwrap();
    run_git(&repo_dir, &["add", "-A"], true).unwrap();
    run_git(&repo_dir, &["commit", "-m", "init"], true).unwrap();

    let engine = ParleyEngine::open(ParleyConfig::new(parley_home.clone())).unwrap();
    let pipe = pipe_name_for_home(&parley_home);
    let server = start_named_pipe_server(engine.clone(), pipe.clone()).unwrap();
    let client = IpcClient::new(pipe);

    // 1. rooms.create serializes custom_system_prompt and all Phase A member metadata
    let created = client
        .call(
            "rooms.create",
            json!({
                "title": "Phase A Room",
                "repo_path": repo_dir.to_string_lossy(),
                "custom_system_prompt": "Always cite file paths."
            }),
        )
        .await
        .unwrap();
    let rid = created["room"]["room_id"].as_str().unwrap().to_string();
    assert_eq!(created["room"]["custom_system_prompt"], "Always cite file paths.");
    for m in created["members"].as_array().unwrap() {
        assert_eq!(m["last_turn_context_tokens"], 0);
        assert_eq!(m["turn_count"], 0);
        assert_eq!(m["last_state_fingerprint"], "");
        assert!(m.get("last_active_at").is_some());
    }

    // 2. Seed native sessions and verify rooms.list / rooms.detail / rooms.get round-trip fields
    engine
        .storage()
        .update_room_member(
            &rid,
            Vendor::Codex,
            &RoomMemberUpdateFields {
                native_session_id: Some("codex-sess-001".to_string()),
                last_turn_context_tokens: Some(42_000),
                turn_count: Some(3),
                last_state_fingerprint: Some("{\"v\":1}".to_string()),
                last_active_at: Some("2026-12-12T10:00:00Z".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
    engine
        .storage()
        .update_room_member(
            &rid,
            Vendor::Claude,
            &RoomMemberUpdateFields {
                native_session_id: Some("claude-sess-001".to_string()),
                last_turn_context_tokens: Some(12_000),
                turn_count: Some(2),
                ..Default::default()
            },
        )
        .unwrap();

    let listed = client.call("rooms.list", Value::Null).await.unwrap();
    assert_eq!(listed["rooms"][0]["custom_system_prompt"], "Always cite file paths.");

    let detail = client
        .call("rooms.detail", json!({ "room_id": rid }))
        .await
        .unwrap();
    let codex_before = detail["members"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["vendor"] == "codex")
        .unwrap();
    assert_eq!(codex_before["last_turn_context_tokens"], 42_000);
    assert_eq!(codex_before["turn_count"], 3);
    assert_eq!(codex_before["last_state_fingerprint"], "{\"v\":1}");
    assert_eq!(codex_before["last_active_at"], "2026-12-12T10:00:00Z");

    // 3. rooms.compact: noop for member without session, rollover for seeded member
    let agy_noop = client
        .call("rooms.compact", json!({ "room_id": rid, "vendor": "agy" }))
        .await
        .unwrap();
    assert_eq!(agy_noop["mode"], "noop");
    assert_eq!(agy_noop["cleared_context_tokens"], 0);

    let codex_rollover = client
        .call(
            "rooms.compact",
            json!({ "room_id": rid, "vendor": "codex", "force_rollover": true }),
        )
        .await
        .unwrap();
    assert_eq!(codex_rollover["room_id"], rid);
    assert_eq!(codex_rollover["vendor"], "codex");
    assert_eq!(codex_rollover["mode"], "rollover");
    assert_eq!(codex_rollover["previous_session_id"], "codex-sess-001");
    assert_eq!(codex_rollover["cleared_context_tokens"], 42_000);

    let after_compact = client
        .call("rooms.get", json!({ "room_id": rid }))
        .await
        .unwrap();
    let codex_after = after_compact["members"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["vendor"] == "codex")
        .unwrap();
    let claude_after = after_compact["members"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["vendor"] == "claude")
        .unwrap();
    assert_eq!(codex_after["native_session_id"], "");
    assert_eq!(codex_after["last_turn_context_tokens"], 0);
    assert_eq!(codex_after["turn_count"], 0);
    assert_eq!(claude_after["native_session_id"], "claude-sess-001");

    // 4. rooms.update: update & clear custom_system_prompt, then archive (clears native sessions)
    let updated_prompt = client
        .call(
            "rooms.update",
            json!({ "room_id": rid, "custom_system_prompt": "Prefer Rust idioms." }),
        )
        .await
        .unwrap();
    assert_eq!(updated_prompt["custom_system_prompt"], "Prefer Rust idioms.");

    let cleared_prompt = client
        .call(
            "rooms.update",
            json!({ "room_id": rid, "custom_system_prompt": "" }),
        )
        .await
        .unwrap();
    assert_eq!(cleared_prompt["custom_system_prompt"], "");

    let archived = client
        .call("rooms.update", json!({ "room_id": rid, "archived": true }))
        .await
        .unwrap();
    assert_eq!(archived["archived"], true);

    let after_archive = client
        .call("rooms.get", json!({ "room_id": rid }))
        .await
        .unwrap();
    let claude_archived = after_archive["members"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["vendor"] == "claude")
        .unwrap();
    assert_eq!(claude_archived["native_session_id"], "");

    // 5. rooms.reset & rooms.delete with branch + event cleanup fields
    let reset = client
        .call("rooms.reset", json!({ "room_id": rid, "vendor": "claude" }))
        .await
        .unwrap();
    assert_eq!(reset["room_id"], rid);

    let branch = format!("parley/{rid}-claude");
    run_git(&repo_dir, &["branch", &branch], true).unwrap();

    let deleted = client
        .call("rooms.delete", json!({ "room_id": rid }))
        .await
        .unwrap();
    assert_eq!(deleted["deleted"], true);
    assert!(deleted["deleted_branches"]
        .as_array()
        .unwrap()
        .iter()
        .any(|b| b == &branch));
    assert!(deleted["pruned_events"].as_u64().unwrap() >= 1);

    server.shutdown().await;
    engine.shutdown().await;
}

#[tokio::test]
async fn named_pipe_ipc_system_gc_dry_run_and_apply() {
    let tmp = TempDir::new().unwrap();
    let parley_home = tmp.path().join("parley-home");
    let repo_dir = tmp.path().join("gc-repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "-b", "main"], true).unwrap();
    run_git(&repo_dir, &["config", "user.name", "GC Test"], true).unwrap();
    run_git(&repo_dir, &["config", "user.email", "gc@parley.local"], true).unwrap();
    std::fs::write(repo_dir.join("README.md"), "# GC Repo\n").unwrap();
    run_git(&repo_dir, &["add", "-A"], true).unwrap();
    run_git(&repo_dir, &["commit", "-m", "init"], true).unwrap();

    let mut cfg = ParleyConfig::new(parley_home.clone());
    cfg.spill_ttl_days = 0;
    let engine = ParleyEngine::open(cfg).unwrap();
    let pipe = pipe_name_for_home(&parley_home);
    let server = start_named_pipe_server(engine.clone(), pipe.clone()).unwrap();
    let client = IpcClient::new(pipe);

    // Register repo and plant an orphan room branch + expired spill file.
    client
        .call(
            "repos.register",
            json!({ "path": repo_dir.to_string_lossy(), "name": "GcRepo" }),
        )
        .await
        .unwrap();

    let orphan_branch = "parley/rm_deadbeef-claude";
    run_git(&repo_dir, &["branch", orphan_branch], true).unwrap();

    let spill_dir = parley_home.join("data").join("spills").join("rm_deadbeef");
    std::fs::create_dir_all(&spill_dir).unwrap();
    let spill_file = spill_dir.join("transcript_0123456789ab.md");
    std::fs::write(&spill_file, "stale transcript\n").unwrap();

    // 1. Dry-run reports candidates without mutating git or disk
    let dry = client
        .call(
            "system.gc",
            json!({
                "dry_run": true,
                "prune_orphan_sessions": false
            }),
        )
        .await
        .unwrap();
    assert_eq!(dry["dry_run"], true);
    assert!(dry["pruned_spill_files"].as_u64().unwrap() >= 1);
    assert!(dry["deleted_branches"]
        .as_array()
        .unwrap()
        .iter()
        .any(|b| b == orphan_branch));
    assert!(spill_file.is_file(), "dry_run must keep spill file");
    let br_check = run_git(&repo_dir, &["branch", "--list", orphan_branch], true).unwrap();
    assert!(
        br_check.stdout.contains(orphan_branch),
        "dry_run must keep orphan branch"
    );

    // 2. Real GC deletes both spill file and orphan branch
    let applied = client
        .call(
            "system.gc",
            json!({
                "dry_run": false,
                "prune_orphan_sessions": false
            }),
        )
        .await
        .unwrap();
    assert_eq!(applied["dry_run"], false);
    assert!(applied["pruned_spill_files"].as_u64().unwrap() >= 1);
    assert!(applied["deleted_branches"]
        .as_array()
        .unwrap()
        .iter()
        .any(|b| b == orphan_branch));
    assert!(!spill_file.exists(), "GC must remove expired spill file");
    let br_after = run_git(&repo_dir, &["branch", "--list", orphan_branch], true).unwrap();
    assert!(
        !br_after.stdout.contains(orphan_branch),
        "GC must delete orphan room branch"
    );

    // 3. Alias `storage.gc` works identically and reports clean state
    let alias_res = client
        .call(
            "storage.gc",
            json!({
                "dry_run": true,
                "prune_orphan_sessions": false
            }),
        )
        .await
        .unwrap();
    assert_eq!(alias_res["dry_run"], true);
    assert_eq!(alias_res["pruned_spill_files"], 0);
    assert!(alias_res["deleted_branches"].as_array().unwrap().is_empty());

    server.shutdown().await;
    engine.shutdown().await;
}

#[tokio::test]
async fn named_pipe_ipc_phase_b_clear_fork_search_file_and_settings() {
    let tmp = TempDir::new().unwrap();
    let parley_home = tmp.path().join("parley-home");
    let repo_dir = tmp.path().join("phase-b-repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "-b", "main"], true).unwrap();
    run_git(&repo_dir, &["config", "user.name", "PhaseB"], true).unwrap();
    run_git(&repo_dir, &["config", "user.email", "phaseb@parley.local"], true).unwrap();
    std::fs::write(repo_dir.join("main.rs"), "fn main() {\n    println!(\"hi\");\n}\n").unwrap();
    std::fs::write(repo_dir.join(".env"), "SECRET=1\n").unwrap();
    run_git(&repo_dir, &["add", "main.rs"], true).unwrap();
    run_git(&repo_dir, &["commit", "-m", "init"], true).unwrap();

    let cfg = ParleyConfig::new(parley_home.clone());
    let engine = ParleyEngine::open(cfg).unwrap();
    let pipe = pipe_name_for_home(&parley_home);
    let server = start_named_pipe_server(engine.clone(), pipe.clone()).unwrap();
    let client = IpcClient::new(pipe);

    // Runtime settings round-trip
    let updated_cfg = client
        .call(
            "settings.update",
            json!({
                "isolate_codex_home": false,
                "isolate_claude_home": true,
                "notify_on_complete": false
            }),
        )
        .await
        .unwrap();
    assert_eq!(updated_cfg["isolate_codex_home"], false);
    assert_eq!(updated_cfg["isolate_claude_home"], true);
    assert_eq!(updated_cfg["notify_on_complete"], false);

    // Create room + clear + fork + search + jailed file preview
    let created = client
        .call(
            "rooms.create",
            json!({
                "title": "Phase B Room",
                "repo_path": repo_dir.to_string_lossy(),
                "members": ["claude", "codex"]
            }),
        )
        .await
        .unwrap();
    let rid = created["room"]["room_id"].as_str().unwrap().to_string();

    let cleared = client
        .call("rooms.clear", json!({ "room_id": rid }))
        .await
        .unwrap();
    assert_eq!(cleared["divider_message"]["attachment"]["kind"], "context_clear");

    let searched = client
        .call("rooms.search", json!({ "query": "新会话开始", "room_id": rid }))
        .await
        .unwrap();
    assert_eq!(searched["total"], 1);

    let forked = client
        .call(
            "rooms.fork",
            json!({ "source_room_id": rid, "title": "Phase B Fork", "include_summary": false }),
        )
        .await
        .unwrap();
    assert_eq!(forked["room"]["title"], "Phase B Fork");

    let preview = client
        .call(
            "rooms.file",
            json!({ "room_id": rid, "rel_path": "main.rs", "start_line": 1, "end_line": 2 }),
        )
        .await
        .unwrap();
    assert_eq!(preview["total_lines"], 3);
    assert_eq!(preview["truncated"], true);

    assert!(
        client
            .call("rooms.file", json!({ "room_id": rid, "rel_path": ".env" }))
            .await
            .is_err(),
        ".env must be blocked over IPC"
    );

    server.shutdown().await;
    engine.shutdown().await;
}

#[tokio::test]
async fn named_pipe_ipc_hardening_pipe_case_trust_validation_oversized_line_and_event_dedup() {
    use parley_ipc::normalize_pipe_name;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::windows::named_pipe::ClientOptions;

    // 1. normalize_pipe_name handles case-insensitive `\\.\PIPE\` prefix without doubling it.
    assert_eq!(
        normalize_pipe_name(r"\\.\PIPE\my-custom-pipe"),
        r"\\.\pipe\my-custom-pipe"
    );
    assert_eq!(
        normalize_pipe_name("plain-pipe"),
        r"\\.\pipe\plain-pipe"
    );

    let tmp = TempDir::new().unwrap();
    let parley_home = tmp.path().join("parley-home");
    let repo_dir = tmp.path().join("trust-repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "-b", "main"], true).unwrap();
    run_git(&repo_dir, &["config", "user.name", "Trust"], true).unwrap();
    run_git(&repo_dir, &["config", "user.email", "trust@parley.local"], true).unwrap();
    std::fs::write(repo_dir.join(".parley.toml"), "test_cmd = \"cargo test\"\n").unwrap();
    run_git(&repo_dir, &["add", "-A"], true).unwrap();
    run_git(&repo_dir, &["commit", "-m", "init"], true).unwrap();

    let engine = ParleyEngine::open(ParleyConfig::new(parley_home.clone())).unwrap();
    let pipe = pipe_name_for_home(&parley_home);
    let server = start_named_pipe_server(engine.clone(), pipe.clone()).unwrap();
    let client = IpcClient::new(pipe.clone());

    // 2. repos.trust_status + repos.trust strict fingerprint validation
    let status = client
        .call("repos.trust_status", json!({ "path": repo_dir.to_string_lossy() }))
        .await
        .unwrap();
    assert_eq!(status["exists"], true);
    assert_eq!(status["trusted"], false);
    let fp = status["fingerprint"].as_str().unwrap().to_string();
    assert!(!fp.is_empty());

    // Non-string fingerprint (integer) must be rejected instead of silently treated as None.
    assert!(
        client
            .call(
                "repos.trust",
                json!({ "path": repo_dir.to_string_lossy(), "fingerprint": 12345 })
            )
            .await
            .is_err(),
        "non-string fingerprint must fail"
    );
    // Empty string fingerprint must be rejected with conflict.
    assert!(
        client
            .call(
                "repos.trust",
                json!({ "path": repo_dir.to_string_lossy(), "fingerprint": "" })
            )
            .await
            .is_err(),
        "empty string fingerprint must fail"
    );
    // Matching fingerprint succeeds.
    let trusted = client
        .call(
            "repos.trust",
            json!({ "path": repo_dir.to_string_lossy(), "fingerprint": fp }),
        )
        .await
        .unwrap();
    assert_eq!(trusted["trusted"], true);

    // 3. Oversized IPC line (>16 MiB) is rejected cleanly and subsequent requests still succeed.
    {
        let stream = ClientOptions::new().open(&pipe).unwrap();
        let (read_half, mut write_half) = tokio::io::split(stream);
        let huge = vec![b'x'; 16 * 1024 * 1024 + 64];
        let _ = write_half.write_all(&huge).await;
        let _ = write_half.write_all(b"\n").await;
        let _ = write_half.flush().await;
        let mut reader = BufReader::new(read_half);
        let mut resp_line = String::new();
        let n = reader.read_line(&mut resp_line).await.unwrap();
        assert!(n > 0);
        let resp: Value = serde_json::from_str(resp_line.trim()).unwrap();
        assert_eq!(resp["ok"], false);
        assert!(resp["error"]
            .as_str()
            .unwrap_or("")
            .contains("maximum line length"));
    }
    let health_after = client.call("health", Value::Null).await.unwrap();
    assert_eq!(health_after["ok"], true);

    // 4. events.subscribe deduplicates replayed vs live broadcast events (strictly increasing seq)
    //    while preserving ephemeral (seq == None) events.
    {
        // Anchor `since_seq` after setup events (e.g. engine/repo setup) so replay only includes
        // our test events.
        let before_seq = engine.events().head_seq();
        engine.events().emit("test.first", json!({ "n": 1 }), "job_dedup");
        let stream = ClientOptions::new().open(&pipe).unwrap();
        let (read_half, mut write_half) = tokio::io::split(stream);
        let sub_req = json!({
            "id": 99,
            "method": "events.subscribe",
            "params": { "since_seq": before_seq, "job_id": "job_dedup" }
        });
        write_half
            .write_all(format!("{sub_req}\n").as_bytes())
            .await
            .unwrap();
        write_half.flush().await.unwrap();

        let mut reader = BufReader::new(read_half);
        let mut ack_line = String::new();
        reader.read_line(&mut ack_line).await.unwrap();
        let ack: Value = serde_json::from_str(ack_line.trim()).unwrap();
        assert_eq!(ack["ok"], true);

        // Emit one ephemeral event and one durable event right after subscribe ack.
        // Even if `test.second` lands before `replay_since` completes (entering both replay and `rx`),
        // server-side seq deduplication guarantees it is delivered exactly once.
        engine
            .events()
            .emit_ephemeral("test.delta", json!({ "d": "hi" }), "job_dedup");
        engine
            .events()
            .emit("test.second", json!({ "n": 2 }), "job_dedup");

        let mut received = Vec::new();
        for _ in 0..3 {
            let mut ev_line = String::new();
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                reader.read_line(&mut ev_line),
            )
            .await
            .expect("timed out waiting for event")
            .unwrap();
            let ev: Value = serde_json::from_str(ev_line.trim()).unwrap();
            received.push(ev["event"].clone());
        }

        // No 4th duplicate frame should arrive.
        let mut extra = String::new();
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(150),
                reader.read_line(&mut extra),
            )
            .await
            .is_err(),
            "unexpected duplicate event frame: {extra}"
        );

        let durable: Vec<&Value> = received.iter().filter(|e| e["seq"].is_i64()).collect();
        let ephemeral: Vec<&Value> = received.iter().filter(|e| e["seq"].is_null()).collect();
        assert_eq!(durable.len(), 2, "expected 2 unique durable events: {received:?}");
        assert_eq!(ephemeral.len(), 1, "expected 1 ephemeral event: {received:?}");
        assert_eq!(durable[0]["type"], "test.first");
        assert_eq!(durable[1]["type"], "test.second");
        assert_eq!(ephemeral[0]["type"], "test.delta");
        let s1 = durable[0]["seq"].as_i64().unwrap();
        let s2 = durable[1]["seq"].as_i64().unwrap();
        assert!(
            s2 > s1,
            "durable event seqs must be strictly increasing without duplicates: {s1}, {s2}"
        );
    }

    server.shutdown().await;
    engine.shutdown().await;
}

#[tokio::test]
async fn named_pipe_ipc_p0_settings_local_config_and_workspace_recovery() {
    use parley_core::git_ops::{
        detect_paused_git_op, get_dirty_files, list_dirty_worktree_files, WorktreeManager,
    };

    let tmp = TempDir::new().unwrap();
    let parley_home = tmp.path().join("parley-home");
    let repo_dir = tmp.path().join("p0-ipc-repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "-b", "main"], true).unwrap();
    run_git(&repo_dir, &["config", "user.name", "IPC P0"], true).unwrap();
    run_git(&repo_dir, &["config", "user.email", "p0@parley.local"], true).unwrap();
    std::fs::write(repo_dir.join("app.txt"), "base\n").unwrap();
    std::fs::write(repo_dir.join(".parley.toml"), "test_cmd = \"echo repo_default\"\n").unwrap();
    run_git(&repo_dir, &["add", "-A"], true).unwrap();
    run_git(&repo_dir, &["commit", "-m", "init"], true).unwrap();

    let engine = ParleyEngine::open(ParleyConfig::new(parley_home.clone())).unwrap();
    let pipe = pipe_name_for_home(&parley_home);
    let server = start_named_pipe_server(engine.clone(), pipe.clone()).unwrap();
    let client = IpcClient::new(pipe);

    // 1. P0-1 & P0-2 settings roundtrip over IPC (with clamping).
    let settings = client
        .call(
            "settings.update",
            json!({
                "claude_write_permission": "full_access",
                "claude_load_project_instructions": false,
                "idle_timeout_sec": 300,
                "max_turn_timeout_sec": 99999
            }),
        )
        .await
        .unwrap();
    assert_eq!(settings["claude_write_permission"], "full_access");
    assert_eq!(settings["claude_load_project_instructions"], false);
    assert_eq!(settings["idle_timeout_sec"], 300);
    assert_eq!(settings["max_turn_timeout_sec"], 14400);

    // 2. P0-3 off-repo local override via repos.config.update & repos.config.clear_local.
    let reg = client
        .call(
            "repos.register",
            json!({ "path": repo_dir.to_string_lossy(), "name": "P0Repo" }),
        )
        .await
        .unwrap();
    let repo_id = reg["repo_id"].as_str().unwrap().to_string();

    let updated = client
        .call(
            "repos.config.update",
            json!({
                "repo_id": repo_id,
                "config": { "test_cmd": "echo local_ipc_ok" }
            }),
        )
        .await
        .unwrap();
    assert_eq!(updated["config"]["test_cmd"], "echo local_ipc_ok");
    assert!(
        get_dirty_files(&repo_dir).unwrap().is_empty(),
        "IPC repos.config.update must not dirty the repository"
    );

    let trust_before = client
        .call("repos.trust_status", json!({ "path": repo_dir.to_string_lossy() }))
        .await
        .unwrap();
    assert_eq!(trust_before["has_local_override"], true);

    let cleared1 = client
        .call(
            "repos.config.clear_local",
            json!({ "path": repo_dir.to_string_lossy() }),
        )
        .await
        .unwrap();
    assert_eq!(cleared1["cleared"], true);

    let cleared2 = client
        .call(
            "repos.config.clear_local",
            json!({ "path": repo_dir.to_string_lossy() }),
        )
        .await
        .unwrap();
    assert_eq!(cleared2["cleared"], false);

    let trust_after = client
        .call("repos.trust_status", json!({ "path": repo_dir.to_string_lossy() }))
        .await
        .unwrap();
    assert_eq!(trust_after["has_local_override"], false);

    // 3. P0-4 workspace health, slot recovery, and main paused git-op abort over IPC.
    let created = client
        .call(
            "rooms.create",
            json!({
                "title": "IPC Recovery Room",
                "repo_path": repo_dir.to_string_lossy(),
                "edit_mode": "isolated",
                "members": ["claude"]
            }),
        )
        .await
        .unwrap();
    let rid = created["room"]["room_id"].as_str().unwrap().to_string();

    // Create Claude's worktree slot via WorktreeManager, dirty it, and quarantine it.
    let cfg = engine.config_snapshot();
    let wm = WorktreeManager::new(engine.storage().clone());
    let slot = wm
        .ensure_slot(&cfg, &repo_dir, "claude", "main", &parley_core::RepoConfig::default())
        .unwrap();
    let claude_wt = std::path::PathBuf::from(&slot.worktree_path);
    std::fs::write(claude_wt.join("dirty_ipc.txt"), "unsaved wip\n").unwrap();
    engine
        .storage()
        .upsert_slot(
            &slot.repo_path,
            "claude",
            &slot.worktree_path,
            slot.port,
            None,
            Some(true),
            Some("ipc_q"),
            Some("Quarantined in IPC test"),
        )
        .unwrap();

    // Create a real MERGE_HEAD conflict on the main repository.
    run_git(&repo_dir, &["checkout", "-q", "-b", "ipc-conflict"], true).unwrap();
    std::fs::write(repo_dir.join("app.txt"), "side\n").unwrap();
    run_git(&repo_dir, &["add", "app.txt"], true).unwrap();
    run_git(&repo_dir, &["commit", "-q", "-m", "side"], true).unwrap();
    run_git(&repo_dir, &["checkout", "-q", "main"], true).unwrap();
    std::fs::write(repo_dir.join("app.txt"), "main\n").unwrap();
    run_git(&repo_dir, &["add", "app.txt"], true).unwrap();
    run_git(&repo_dir, &["commit", "-q", "-m", "main"], true).unwrap();
    let m = run_git(&repo_dir, &["merge", "ipc-conflict"], false).unwrap();
    assert_ne!(m.exit_code, 0);

    let health = client
        .call("rooms.workspace_health", json!({ "room_id": rid }))
        .await
        .unwrap();
    assert_eq!(health["paused_git_op"]["kind"], "merge");
    let broken = health["broken_slots"].as_array().unwrap();
    assert_eq!(broken.len(), 1);
    assert_eq!(broken[0]["vendor"], "claude");
    assert_eq!(broken[0]["quarantined"], true);
    assert!(broken[0]["dirty_files"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f == "dirty_ipc.txt"));

    let recovered = client
        .call(
            "rooms.recover_slot",
            json!({ "room_id": rid, "vendor": "claude", "save_patch": true }),
        )
        .await
        .unwrap();
    assert_eq!(recovered["cleared_quarantine"], true);
    let saved_patch = recovered["saved_patch_path"].as_str().unwrap();
    assert!(std::path::Path::new(saved_patch).is_file());
    assert!(list_dirty_worktree_files(&claude_wt).unwrap().is_empty());

    let aborted = client
        .call("rooms.abort_git_op", json!({ "room_id": rid }))
        .await
        .unwrap();
    assert_eq!(aborted["aborted_op"], "merge");
    assert!(detect_paused_git_op(&repo_dir).is_none());

    let health_after = client
        .call("rooms.workspace_health", json!({ "room_id": rid }))
        .await
        .unwrap();
    assert!(health_after["paused_git_op"].is_null());
    assert!(health_after["broken_slots"].as_array().unwrap().is_empty());

    server.shutdown().await;
    engine.shutdown().await;
}

#[tokio::test]
async fn named_pipe_ipc_wave1b_models_pagination_message_delete_stop_and_file_anchors() {
    use parley_core::rooms::storage::NewRoomMessage;
    use parley_core::{RoomMessageStatus, RoomSender, RoomTurnMode, Vendor};

    let tmp = TempDir::new().unwrap();
    let parley_home = tmp.path().join("parley-home");
    let repo_dir = tmp.path().join("wave1b-repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "-b", "main"], true).unwrap();
    run_git(&repo_dir, &["config", "user.name", "Wave1B"], true).unwrap();
    run_git(&repo_dir, &["config", "user.email", "wave1b@parley.local"], true).unwrap();
    let src = (1..=30)
        .map(|i| format!("row_{i:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(repo_dir.join("lib.rs"), format!("{src}\n")).unwrap();
    run_git(&repo_dir, &["add", "lib.rs"], true).unwrap();
    run_git(&repo_dir, &["commit", "-m", "init"], true).unwrap();

    let engine = ParleyEngine::open(ParleyConfig::new(parley_home.clone())).unwrap();
    let pipe = pipe_name_for_home(&parley_home);
    let server = start_named_pipe_server(engine.clone(), pipe.clone()).unwrap();
    let client = IpcClient::new(pipe);

    // 1. models.list (instant Tier 0 snapshot)
    let models = client.call("models.list", Value::Null).await.unwrap();
    for v in ["claude", "codex", "agy"] {
        assert!(
            !models["vendors"][v]["models"].as_array().unwrap().is_empty(),
            "expected non-empty Tier 0 catalog for {v}"
        );
    }

    // 2. Create default-titled room + seed messages for pagination & delete roundtrips
    let created = client
        .call(
            "rooms.create",
            json!({
                "repo_path": repo_dir.to_string_lossy(),
                "members": ["claude", "codex"]
            }),
        )
        .await
        .unwrap();
    let rid = created["room"]["room_id"].as_str().unwrap().to_string();
    assert_eq!(created["room"]["title_is_default"], true);

    let mut msg_ids = Vec::new();
    for i in 1..=8 {
        let reply_to = if i % 2 == 0 {
            msg_ids.last().copied()
        } else {
            None
        };
        let m = engine
            .storage()
            .insert_room_message(&NewRoomMessage {
                room_id: rid.clone(),
                sender: if i % 2 == 1 {
                    RoomSender::User
                } else {
                    RoomSender::Vendor(Vendor::Claude)
                },
                status: RoomMessageStatus::Done,
                mode: RoomTurnMode::Readonly,
                content_md: format!("ipc_msg_token_{i:02}"),
                mentions: Vec::new(),
                reply_to_msg_id: reply_to,
                auto_round: 0,
                attachment: None,
                images: Vec::new(),
            })
            .unwrap();
        msg_ids.push(m.msg_id);
    }

    // 3. rooms.messages.around & rooms.messages.after
    let around = client
        .call(
            "rooms.messages.around",
            json!({ "room_id": rid, "target_msg_id": msg_ids[3], "before": 1, "after": 1 }),
        )
        .await
        .unwrap();
    assert_eq!(around["target_msg_id"], msg_ids[3]);
    assert_eq!(around["has_older"], true);
    assert_eq!(around["has_newer"], true);
    assert_eq!(around["messages"].as_array().unwrap().len(), 3);

    let after = client
        .call(
            "rooms.messages.after",
            json!({ "room_id": rid, "after_msg_id": msg_ids[4], "limit": 2 }),
        )
        .await
        .unwrap();
    assert_eq!(after["has_older"], true);
    assert_eq!(after["has_newer"], true);
    assert_eq!(after["messages"].as_array().unwrap().len(), 2);

    // 4. rooms.file with :line:col & file:///#L range
    let f1 = client
        .call("rooms.file", json!({ "room_id": rid, "rel_path": "lib.rs:12:4" }))
        .await
        .unwrap();
    assert_eq!(f1["focus_line"], 12);
    assert!(f1["content"].as_str().unwrap().contains("row_12"));

    let abs_posix = repo_dir.join("lib.rs").to_string_lossy().replace('\\', "/");
    let url = format!("file:///{abs_posix}#L5-L7");
    let f2 = client
        .call("rooms.file", json!({ "room_id": rid, "rel_path": url }))
        .await
        .unwrap();
    assert_eq!(f2["start_line"], 5);
    assert_eq!(f2["end_line"], 7);
    assert_eq!(f2["focus_line"], 5);

    // 5. rooms.stop with optional vendor / msg_id
    let stop_v = client
        .call("rooms.stop", json!({ "room_id": rid, "vendor": "claude" }))
        .await
        .unwrap();
    assert_eq!(stop_v["vendor"], "claude");
    assert_eq!(stop_v["cancelled"], 0);
    let stop_m = client
        .call("rooms.stop", json!({ "room_id": rid, "msg_id": msg_ids[1] }))
        .await
        .unwrap();
    assert_eq!(stop_m["msg_id"], msg_ids[1]);
    assert_eq!(stop_m["stopped"], false);

    // 6. rooms.message.delete (Turn scope removes user msg + reply + FTS5 entries)
    let del_turn = client
        .call(
            "rooms.message.delete",
            json!({ "room_id": rid, "msg_id": msg_ids[6], "scope": "turn" }),
        )
        .await
        .unwrap();
    assert_eq!(
        del_turn["deleted_msg_ids"],
        json!([msg_ids[6], msg_ids[7]])
    );
    let search_deleted = client
        .call(
            "rooms.search",
            json!({ "query": "ipc_msg_token_08", "room_id": rid }),
        )
        .await
        .unwrap();
    assert_eq!(search_deleted["total"], 0);

    server.shutdown().await;
    engine.shutdown().await;
}

#[tokio::test]
async fn named_pipe_ipc_claude_execution_mode_and_auto_relay_cap_roundtrip() {
    let tmp = TempDir::new().unwrap();
    let parley_home = tmp.path().join("parley-home");
    let engine = ParleyEngine::open(ParleyConfig::new(parley_home.clone())).unwrap();
    let pipe = pipe_name_for_home(&parley_home);
    let server = start_named_pipe_server(engine.clone(), pipe.clone()).unwrap();
    let client = IpcClient::new(pipe);

    // 1. Default values visible via `settings.get` (Phase 3B default is `interactive_pty`;
    //    auto-relay cap defaults to `0` = unlimited with 90% 5h quota braking).
    let initial = client.call("settings.get", Value::Null).await.unwrap();
    assert_eq!(initial["claude_auto_relay_max_rounds"], 0);
    assert_eq!(initial["claude_execution_mode"], "interactive_pty");

    // 2. Switch execution mode to `headless_print` and set cap above max (99 -> clamped to 20).
    let updated = client
        .call(
            "settings.update",
            json!({
                "claude_execution_mode": "headless_print",
                "claude_auto_relay_max_rounds": 99
            }),
        )
        .await
        .unwrap();
    assert_eq!(updated["claude_execution_mode"], "headless_print");
    assert_eq!(updated["claude_auto_relay_max_rounds"], 20);

    // 3. Switch back to `interactive_pty` and `0` (unlimited) and verify `config.toml` persistence.
    let updated2 = client
        .call(
            "settings.update",
            json!({
                "claude_execution_mode": "interactive_pty",
                "claude_auto_relay_max_rounds": 0
            }),
        )
        .await
        .unwrap();
    assert_eq!(updated2["claude_execution_mode"], "interactive_pty");
    assert_eq!(updated2["claude_auto_relay_max_rounds"], 0);

    let reloaded = ParleyConfig::new(parley_home);
    assert_eq!(
        reloaded.claude_execution_mode,
        parley_core::config::ClaudeExecutionMode::InteractivePty
    );
    assert_eq!(reloaded.claude_auto_relay_max_rounds, 0);

    server.shutdown().await;
    engine.shutdown().await;
}

#[tokio::test]
async fn named_pipe_ipc_arbiter_config_dpapi_secret_test_and_auto_collab_mode() {
    let tmp = TempDir::new().unwrap();
    let parley_home = tmp.path().join("parley-home");
    let engine = ParleyEngine::open(ParleyConfig::new(parley_home.clone())).unwrap();
    let pipe = pipe_name_for_home(&parley_home);
    let server = start_named_pipe_server(engine.clone(), pipe.clone()).unwrap();
    let client = IpcClient::new(pipe);

    // 1. config.get exposes native context default (agy_auto_rollover_ratio == 0.0) and arbiter view.
    let initial = client.call("config.get", Value::Null).await.unwrap();
    assert_eq!(initial["agy_auto_rollover_ratio"].as_f64().unwrap(), 0.0);
    assert_eq!(initial["arbiter"]["mode"], "off");
    assert_eq!(initial["arbiter"]["timeout_sec"], 30);
    assert_eq!(initial["arbiter"]["has_api_key"], false);
    assert!(initial["arbiter"].get("api_key").is_none());

    // 2. arbiter.test when Off returns a clean structured result without crashing or hitting network.
    let test_off = client.call("arbiter.test", Value::Null).await.unwrap();
    assert_eq!(test_off["ok"], false);
    assert_eq!(test_off["mode"], "off");

    // 3. config.update configures External API with secret key — never returned in plaintext or config.toml.
    let secret = "sk-ipc-dpapi-secret-999";
    let upd_api = client
        .call(
            "config.update",
            json!({
                "arbiter": {
                    "mode": "api",
                    "api": {
                        "provider": "openai_compat",
                        "base_url": "https://api.example.invalid/v1",
                        "model": "gpt-4o-mini",
                        "api_key": secret
                    },
                    "timeout_sec": 12
                }
            }),
        )
        .await
        .unwrap();
    let upd_api_str = serde_json::to_string(&upd_api).unwrap();
    assert!(!upd_api_str.contains(secret), "IPC config.update must never echo plaintext api_key");
    assert!(upd_api["arbiter"].get("api_key").is_none());
    assert_eq!(upd_api["arbiter"]["mode"], "api");
    assert_eq!(upd_api["arbiter"]["has_api_key"], true);
    assert_eq!(upd_api["arbiter"]["api"]["model"], "gpt-4o-mini");
    assert_eq!(upd_api["arbiter"]["timeout_sec"], 12);

    let cfg_get = client.call("config.get", Value::Null).await.unwrap();
    let cfg_get_str = serde_json::to_string(&cfg_get).unwrap();
    assert!(!cfg_get_str.contains(secret), "IPC config.get must never return plaintext api_key");
    assert!(cfg_get["arbiter"].get("api_key").is_none());
    assert_eq!(cfg_get["arbiter"]["has_api_key"], true);

    let cfg_toml = std::fs::read_to_string(parley_home.join("config.toml")).unwrap_or_default();
    assert!(!cfg_toml.contains(secret), "config.toml must never store plaintext api_key");

    // 4. With arbiter enabled, rooms.create defaults to `auto` collab_mode; explicit override works too.
    let room_auto = client
        .call(
            "rooms.create",
            json!({
                "title": "Auto Default Room",
                "members": ["claude", "codex"]
            }),
        )
        .await
        .unwrap();
    let auto_rid = room_auto["room"]["room_id"].as_str().unwrap().to_string();
    assert_eq!(room_auto["room"]["collab_mode"], "auto");

    let room_discuss = client
        .call(
            "rooms.update",
            json!({
                "room_id": auto_rid,
                "collab_mode": "discuss"
            }),
        )
        .await
        .unwrap();
    assert_eq!(room_discuss["collab_mode"], "discuss");

    let room_back_auto = client
        .call(
            "rooms.update",
            json!({
                "room_id": auto_rid,
                "collab_mode": "auto"
            }),
        )
        .await
        .unwrap();
    assert_eq!(room_back_auto["collab_mode"], "auto");

    // 5. Clear API key with empty string & switch to Local CLI arbiter.
    let cleared = client
        .call(
            "config.update",
            json!({
                "arbiter": {
                    "mode": "cli",
                    "cli": {
                        "vendor": "claude",
                        "model": "haiku",
                        "effort": "low"
                    },
                    "api": {
                        "api_key": ""
                    }
                }
            }),
        )
        .await
        .unwrap();
    assert_eq!(cleared["arbiter"]["mode"], "cli");
    assert_eq!(cleared["arbiter"]["cli"]["vendor"], "claude");
    assert_eq!(cleared["arbiter"]["cli"]["model"], "haiku");
    assert_eq!(cleared["arbiter"]["cli"]["effort"], "low");
    assert_eq!(cleared["arbiter"]["has_api_key"], false);

    server.shutdown().await;
    engine.shutdown().await;
}

#[tokio::test]
async fn named_pipe_ipc_arbiter_vendor_and_provider_switch_resets_stale_defaults() {
    use parley_core::{ArbiterApiProvider, ArbiterCliConfig, Vendor};

    let tmp = TempDir::new().unwrap();
    let parley_home = tmp.path().join("parley-home");
    let engine = ParleyEngine::open(ParleyConfig::new(parley_home.clone())).unwrap();
    let pipe = pipe_name_for_home(&parley_home);
    let server = start_named_pipe_server(engine.clone(), pipe.clone()).unwrap();
    let client = IpcClient::new(pipe);

    // 1. Switching CLI vendor without specifying model/effort resets to the target vendor's defaults
    //    (never leaving Agy's `gemini-4-carbon-low` active on Claude, or Claude's `haiku` on Codex).
    let claude_def = ArbiterCliConfig::default_for_vendor(Vendor::Claude);
    let to_claude = client
        .call(
            "settings.update",
            json!({
                "arbiter": {
                    "mode": "cli",
                    "cli": { "vendor": "claude" }
                }
            }),
        )
        .await
        .unwrap();
    assert_eq!(to_claude["arbiter"]["cli"]["vendor"], "claude");
    assert_eq!(to_claude["arbiter"]["cli"]["model"], claude_def.model);
    assert_eq!(to_claude["arbiter"]["cli"]["effort"], claude_def.effort);

    let codex_def = ArbiterCliConfig::default_for_vendor(Vendor::Codex);
    let to_codex = client
        .call(
            "settings.update",
            json!({
                "arbiter": {
                    "cli": { "vendor": "codex" }
                }
            }),
        )
        .await
        .unwrap();
    assert_eq!(to_codex["arbiter"]["cli"]["vendor"], "codex");
    assert_eq!(to_codex["arbiter"]["cli"]["model"], codex_def.model);
    assert_eq!(to_codex["arbiter"]["cli"]["effort"], codex_def.effort);

    // Explicit model/effort overrides still apply when switching vendor.
    let to_claude_explicit = client
        .call(
            "settings.update",
            json!({
                "arbiter": {
                    "cli": { "vendor": "claude", "model": "sonnet", "effort": "medium" }
                }
            }),
        )
        .await
        .unwrap();
    assert_eq!(to_claude_explicit["arbiter"]["cli"]["vendor"], "claude");
    assert_eq!(to_claude_explicit["arbiter"]["cli"]["model"], "sonnet");
    assert_eq!(to_claude_explicit["arbiter"]["cli"]["effort"], "medium");

    // 2. Switching External API provider without base_url/model resets stale OpenAI defaults
    //    to the target provider's built-in endpoint and model.
    let to_gemini = client
        .call(
            "settings.update",
            json!({
                "arbiter": {
                    "mode": "api",
                    "api": { "provider": "gemini" }
                }
            }),
        )
        .await
        .unwrap();
    assert_eq!(to_gemini["arbiter"]["api"]["provider"], "gemini");
    assert_eq!(
        to_gemini["arbiter"]["api"]["base_url"],
        ArbiterApiProvider::Gemini.default_base_url()
    );
    assert_eq!(
        to_gemini["arbiter"]["api"]["model"],
        ArbiterApiProvider::Gemini.default_model()
    );

    let to_anthropic = client
        .call(
            "settings.update",
            json!({
                "arbiter": {
                    "api": { "provider": "anthropic" }
                }
            }),
        )
        .await
        .unwrap();
    assert_eq!(to_anthropic["arbiter"]["api"]["provider"], "anthropic");
    assert_eq!(
        to_anthropic["arbiter"]["api"]["base_url"],
        ArbiterApiProvider::Anthropic.default_base_url()
    );
    assert_eq!(
        to_anthropic["arbiter"]["api"]["model"],
        ArbiterApiProvider::Anthropic.default_model()
    );

    // Explicit custom endpoint/model still win on provider switch.
    let to_custom = client
        .call(
            "settings.update",
            json!({
                "arbiter": {
                    "api": {
                        "provider": "openai_compat",
                        "base_url": "https://proxy.example.invalid/v1",
                        "model": "custom-arbiter-1"
                    }
                }
            }),
        )
        .await
        .unwrap();
    assert_eq!(to_custom["arbiter"]["api"]["provider"], "openai_compat");
    assert_eq!(
        to_custom["arbiter"]["api"]["base_url"],
        "https://proxy.example.invalid/v1"
    );
    assert_eq!(to_custom["arbiter"]["api"]["model"], "custom-arbiter-1");

    // Verify config.toml persistence on reload.
    let reloaded = ParleyConfig::new(parley_home);
    assert_eq!(reloaded.arbiter.cli.vendor, Vendor::Claude);
    assert_eq!(reloaded.arbiter.cli.model, "sonnet");
    assert_eq!(reloaded.arbiter.api.provider, ArbiterApiProvider::OpenAiCompat);
    assert_eq!(reloaded.arbiter.api.base_url, "https://proxy.example.invalid/v1");
    assert_eq!(reloaded.arbiter.api.model, "custom-arbiter-1");

    server.shutdown().await;
    engine.shutdown().await;
}

#[tokio::test]
async fn named_pipe_ipc_skills_list_roundtrip() {
    let tmp = TempDir::new().unwrap();
    let parley_home = tmp.path().join("parley-home");
    let repo_dir = tmp.path().join("skills-repo");
    std::fs::create_dir_all(repo_dir.join(".claude").join("skills").join("ipc-demo")).unwrap();
    std::fs::write(
        repo_dir
            .join(".claude")
            .join("skills")
            .join("ipc-demo")
            .join("SKILL.md"),
        "---\nname: ipc-demo\ndescription: IPC demo project skill\n---\nDo IPC demo\n",
    )
    .unwrap();

    let engine = ParleyEngine::open(ParleyConfig::new(parley_home.clone())).unwrap();
    let pipe = pipe_name_for_home(&parley_home);
    let server = start_named_pipe_server(engine.clone(), pipe.clone()).unwrap();
    let client = IpcClient::new(pipe);

    let created = client
        .call(
            "rooms.create",
            json!({
                "title": "IPC Skills Room",
                "repo_path": repo_dir.to_string_lossy(),
            }),
        )
        .await
        .unwrap();
    let rid = created["room"]["room_id"].as_str().unwrap().to_string();

    for method in ["skills.list", "rooms.skills.list"] {
        let res = client
            .call(method, json!({ "room_id": rid, "refresh": true }))
            .await
            .unwrap();
        let skills = res["skills"].as_array().expect("skills array");
        assert!(
            skills
                .iter()
                .any(|s| s["name"] == "ipc-demo" && s["is_project_local"] == true),
            "{method} response missing project-local ipc-demo skill: {res}"
        );
    }

    server.shutdown().await;
    engine.shutdown().await;
}
