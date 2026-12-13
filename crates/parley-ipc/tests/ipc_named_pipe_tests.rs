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
