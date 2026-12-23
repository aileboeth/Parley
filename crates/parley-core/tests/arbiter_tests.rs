use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use parley_core::arbiter::{
    arbiter_cwd_path, arbiter_secret_path, build_agy_arbiter_argv, build_codex_arbiter_argv,
    build_curl_arbiter_argv, build_entry_prompt, build_handoff_prompt, build_handoff_prompt_within, build_stop_loss_prompt,
    HANDOFF_PROMPT_BYTES, HANDOFF_PROMPT_BYTES_CLAUDE_CLI,
    clear_arbiter_api_key, dpapi_protect, dpapi_unprotect, extract_json_object,
    has_arbiter_api_key, load_arbiter_api_key, parse_entry_decision, parse_handoff_decision,
    parse_stop_loss_decision, save_arbiter_api_key, scrub_arbiter_text, test_arbiter_connection,
    user_request_forbids_write, ArbiterFuture, ArbiterService, ArbiterTestRequest,
    ClaudeArbiterRequest, ClaudeArbiterTransport, EntryAction, EntryDecision, EntrySnapshot,
    HandoffAction, HandoffSnapshot, InflightAction, InflightTurnSummary, MockArbiterTransport,
    RecentMessageSummary, StopLossSnapshot,
};
use parley_core::config::{
    default_agy_auto_rollover_ratio, default_arbiter_timeout_sec,
    default_claude_autocompact_tokens, ArbiterApiConfig, ArbiterApiConfigUpdate,
    ArbiterApiProvider, ArbiterCliConfig, ArbiterCliConfigUpdate, ArbiterConfig,
    ArbiterConfigUpdate, ArbiterMode, ParleyConfig, CURRENT_GLOBAL_CONFIG_VERSION,
};
use parley_core::models::Vendor;
use parley_core::rooms::models::{RoomCollabMode, RoomEditMode, RoomMessageStatus, RoomTurnMode};
use parley_core::rooms::storage::{NewRoomRecord, RoomUpdateFields};
use parley_core::storage::Storage;
use parley_core::{ParleyError, Result};
use tempfile::TempDir;

// ---------------------------------------------------------------------------
// 1. Native context defaults & Arbiter config TOML roundtrip (zero plaintext key)
// ---------------------------------------------------------------------------

#[test]
fn native_context_defaults_and_config_roundtrip() {
    assert_eq!(default_agy_auto_rollover_ratio(), 0.0);
    assert_eq!(default_claude_autocompact_tokens(), 0);
    assert_eq!(default_arbiter_timeout_sec(), 30);

    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("parley-home");
    let mut cfg = ParleyConfig::new(home.clone());
    assert_eq!(cfg.agy_auto_rollover_ratio, 0.0);
    assert_eq!(cfg.claude_autocompact_tokens, 0);
    assert_eq!(cfg.arbiter.mode, ArbiterMode::Off);
    assert_eq!(cfg.arbiter.timeout_sec, 30);
    assert!(!cfg.arbiter.is_enabled());

    // Saving default 0.0 must reload as 0.0 (must NOT be clamped up to 0.30).
    cfg.save_global_overrides().unwrap();
    let reloaded = ParleyConfig::new(home.clone());
    assert_eq!(reloaded.agy_auto_rollover_ratio, 0.0);
    assert_eq!(reloaded.arbiter.mode, ArbiterMode::Off);

    // Explicit non-zero ratio is preserved; out-of-range positive values clamp to 0.30..=0.95.
    cfg.agy_auto_rollover_ratio = 0.72;
    cfg.save_global_overrides().unwrap();
    let reloaded_nonzero = ParleyConfig::new(home.clone());
    assert!((reloaded_nonzero.agy_auto_rollover_ratio - 0.72).abs() < 1e-4);

    // Arbiter update with CLI + API settings + DPAPI secret.
    let secret = "sk-parley-super-secret-key-98765";
    let upd = ArbiterConfigUpdate {
        mode: Some(ArbiterMode::Api),
        timeout_sec: Some(20),
        cli: Some(ArbiterCliConfigUpdate {
            vendor: Some(Vendor::Claude),
            model: Some("haiku".to_string()),
            effort: Some("low".to_string()),
        }),
        api: Some(ArbiterApiConfigUpdate {
            provider: Some(ArbiterApiProvider::Anthropic),
            base_url: Some("https://api.anthropic.com/v1/".to_string()),
            model: Some("claude-haiku-4-5".to_string()),
            api_key: Some(secret.to_string()),
        }),
    };

    // Debug output MUST redact api_key.
    let dbg = format!("{upd:?}");
    assert!(!dbg.contains(secret), "Debug leaked plaintext key: {dbg}");
    assert!(dbg.contains("<redacted>"));

    cfg.apply_arbiter_update(upd).unwrap();
    cfg.save_global_overrides().unwrap();

    // Global config.toml MUST NOT contain the plaintext API key.
    let toml_text = std::fs::read_to_string(cfg.global_config_path()).unwrap();
    assert!(
        !toml_text.contains(secret),
        "config.toml leaked plaintext API key!"
    );
    assert!(toml_text.contains("[arbiter]"));
    assert!(toml_text.contains("mode = \"api\""));
    assert!(toml_text.contains("provider = \"anthropic\""));

    // Reload from disk and verify SettingsSnapshot exposes `has_api_key == true` with zero secret.
    let reloaded2 = ParleyConfig::new(home.clone());
    assert_eq!(reloaded2.arbiter.mode, ArbiterMode::Api);
    assert_eq!(reloaded2.arbiter.timeout_sec, 20);
    assert_eq!(reloaded2.arbiter.cli.vendor, Vendor::Claude);
    assert_eq!(reloaded2.arbiter.cli.model, "haiku");
    assert_eq!(reloaded2.arbiter.cli.effort, "low");
    assert_eq!(reloaded2.arbiter.api.provider, ArbiterApiProvider::Anthropic);
    assert_eq!(
        reloaded2.arbiter.api.base_url,
        "https://api.anthropic.com/v1"
    );
    assert_eq!(reloaded2.arbiter.api.model, "claude-haiku-4-5");

    let snap = reloaded2.settings_snapshot();
    assert!(snap.arbiter.has_api_key);
    let snap_json = serde_json::to_string(&snap).unwrap();
    assert!(!snap_json.contains(secret));

    // Partial update with `api_key: None` preserves existing DPAPI secret.
    let mut cfg3 = reloaded2;
    cfg3.apply_arbiter_update(ArbiterConfigUpdate {
        api: Some(ArbiterApiConfigUpdate {
            model: Some("claude-haiku-4-5-20251001".to_string()),
            api_key: None,
            ..Default::default()
        }),
        ..Default::default()
    })
    .unwrap();
    assert!(has_arbiter_api_key(&home));
    assert_eq!(
        load_arbiter_api_key(&home).unwrap().as_deref(),
        Some(secret)
    );

    // Partial update with `api_key: Some("")` clears the DPAPI secret.
    cfg3.apply_arbiter_update(ArbiterConfigUpdate {
        api: Some(ArbiterApiConfigUpdate {
            api_key: Some(String::new()),
            ..Default::default()
        }),
        ..Default::default()
    })
    .unwrap();
    assert!(!has_arbiter_api_key(&home));
    assert!(!cfg3.settings_snapshot().arbiter.has_api_key);
    assert_eq!(load_arbiter_api_key(&home).unwrap(), None);
}

#[test]
fn arbiter_cli_and_api_provider_presets() {
    let claude = ArbiterCliConfig::default_for_vendor(Vendor::Claude);
    assert_eq!(claude.model, "haiku");
    assert_eq!(claude.effort, "low");

    let codex = ArbiterCliConfig::default_for_vendor(Vendor::Codex);
    assert_eq!(codex.model, "gpt-6-luna");
    assert_eq!(codex.effort, "low");

    let agy = ArbiterCliConfig::default_for_vendor(Vendor::Agy);
    assert_eq!(agy.model, "gemini-4-carbon-low");
    assert_eq!(agy.effort, "");

    assert_eq!(
        serde_json::to_string(&ArbiterApiProvider::OpenAiCompat).unwrap(),
        "\"openai_compat\""
    );
    assert_eq!(
        ArbiterApiProvider::from_str("openai_compat").unwrap(),
        ArbiterApiProvider::OpenAiCompat
    );
    assert_eq!(
        ArbiterApiProvider::from_str("gemini").unwrap(),
        ArbiterApiProvider::Gemini
    );
    assert_eq!(
        ArbiterApiProvider::from_str("anthropic").unwrap(),
        ArbiterApiProvider::Anthropic
    );
    assert!(ArbiterApiProvider::from_str("unknown_vendor").is_err());

    let clamped = ArbiterConfig {
        timeout_sec: 1,
        ..Default::default()
    }
    .sanitized();
    assert_eq!(clamped.timeout_sec, 3);
    let clamped_hi = ArbiterConfig {
        timeout_sec: 999,
        ..Default::default()
    }
    .sanitized();
    assert_eq!(clamped_hi.timeout_sec, 60);
}

// ---------------------------------------------------------------------------
// 2. Windows DPAPI Encrypt / Decrypt & Atomic File Storage
// ---------------------------------------------------------------------------

#[cfg(windows)]
#[test]
fn dpapi_protect_unprotect_and_file_storage_roundtrip() {
    let secret_str = "sk-proj-TestKey_2026_中文符号!@#$%^&*()";
    let blob = dpapi_protect(secret_str.as_bytes()).unwrap();
    assert!(!blob.is_empty());
    assert_ne!(blob, secret_str.as_bytes());
    // Raw ciphertext must not contain plaintext bytes.
    assert!(
        !blob
            .windows(secret_str.len())
            .any(|w| w == secret_str.as_bytes()),
        "DPAPI ciphertext should not contain plaintext bytes"
    );

    let recovered = dpapi_unprotect(&blob).unwrap();
    assert_eq!(recovered, secret_str.as_bytes());

    // Tampered ciphertext must fail decryption.
    let mut bad = blob.clone();
    if let Some(last) = bad.last_mut() {
        *last ^= 0xFF;
    }
    assert!(dpapi_unprotect(&bad).is_err());

    // File-level save/load/clear under isolated temp PARLEY_HOME.
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("parley-dpapi");
    assert!(!has_arbiter_api_key(&home));
    assert_eq!(load_arbiter_api_key(&home).unwrap(), None);

    save_arbiter_api_key(&home, secret_str).unwrap();
    assert!(has_arbiter_api_key(&home));
    let secret_file = arbiter_secret_path(&home);
    assert!(secret_file.is_file());
    let disk_bytes = std::fs::read(&secret_file).unwrap();
    assert!(
        !disk_bytes
            .windows(secret_str.len())
            .any(|w| w == secret_str.as_bytes()),
        "arbiter-secret.dpapi must not store plaintext"
    );
    assert_eq!(
        load_arbiter_api_key(&home).unwrap().as_deref(),
        Some(secret_str)
    );

    // Overwrite atomically with a second key.
    save_arbiter_api_key(&home, "sk-second-key").unwrap();
    assert_eq!(
        load_arbiter_api_key(&home).unwrap().as_deref(),
        Some("sk-second-key")
    );

    // Control characters in API keys are rejected (prevents HTTP header injection).
    let err = save_arbiter_api_key(&home, "sk-bad\r\nX-Injected: 1").unwrap_err();
    assert!(matches!(err, ParleyError::InvalidInput(_)));

    // Clear removes file cleanly.
    assert!(clear_arbiter_api_key(&home).unwrap());
    assert!(!clear_arbiter_api_key(&home).unwrap());
    assert!(!has_arbiter_api_key(&home));
    assert_eq!(load_arbiter_api_key(&home).unwrap(), None);
}

// ---------------------------------------------------------------------------
// 3. RoomCollabMode::Auto Model & SQLite DB Roundtrip
// ---------------------------------------------------------------------------

#[test]
fn room_collab_mode_auto_parse_serialize_and_db_roundtrip() {
    assert_eq!(RoomCollabMode::default(), RoomCollabMode::Discuss);
    assert_eq!(RoomCollabMode::Auto.as_str(), "auto");
    assert!(RoomCollabMode::Auto.is_auto());
    assert!(!RoomCollabMode::Auto.allows_write());
    assert!(!RoomCollabMode::Discuss.is_auto());

    assert_eq!(RoomCollabMode::from_str("auto").unwrap(), RoomCollabMode::Auto);
    assert_eq!(RoomCollabMode::from_str("ARBITER").unwrap(), RoomCollabMode::Auto);
    assert_eq!(RoomCollabMode::from_str("smart").unwrap(), RoomCollabMode::Auto);
    assert_eq!(RoomCollabMode::from_str("discuss").unwrap(), RoomCollabMode::Discuss);
    assert_eq!(
        RoomCollabMode::from_str("parallel_dev").unwrap(),
        RoomCollabMode::ParallelDev
    );
    assert_eq!(
        RoomCollabMode::from_str("sequential_dev").unwrap(),
        RoomCollabMode::SequentialDev
    );
    assert!(RoomCollabMode::from_str("invalid_mode").is_err());

    let ser = serde_json::to_string(&RoomCollabMode::Auto).unwrap();
    assert_eq!(ser, "\"auto\"");
    let de: RoomCollabMode = serde_json::from_str(&ser).unwrap();
    assert_eq!(de, RoomCollabMode::Auto);

    let tmp = TempDir::new().unwrap();
    let storage = Storage::open(
        tmp.path().join("data").join("parley.db"),
        tmp.path().join("data").join("jobs"),
    )
    .unwrap();

    let created = storage
        .create_room(
            &NewRoomRecord {
                room_id: "rm_auto_1".to_string(),
                title: "Auto Room".to_string(),
                repo_path: String::new(),
                base_branch: String::new(),
                edit_mode: RoomEditMode::Isolated,
                auto_chat_enabled: true,
                auto_chat_max_rounds: 3,
                write_lock_sticky: false,
                custom_system_prompt: String::new(),
                title_is_default: false,
                collab_mode: RoomCollabMode::Auto,
            },
            &Vendor::ALL,
        )
        .unwrap();
    assert_eq!(created.collab_mode, RoomCollabMode::Auto);

    let fetched = storage.get_room("rm_auto_1").unwrap().unwrap();
    assert_eq!(fetched.collab_mode, RoomCollabMode::Auto);

    let listed = storage.list_rooms(false, None).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].collab_mode, RoomCollabMode::Auto);

    let updated = storage
        .update_room(
            "rm_auto_1",
            &RoomUpdateFields {
                collab_mode: Some(RoomCollabMode::SequentialDev),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(updated.collab_mode, RoomCollabMode::SequentialDev);

    let back_to_auto = storage
        .update_room(
            "rm_auto_1",
            &RoomUpdateFields {
                collab_mode: Some(RoomCollabMode::Auto),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(back_to_auto.collab_mode, RoomCollabMode::Auto);

    // Existing legacy rooms (created before `collab_mode` column existed) default to Discuss.
    let legacy_tmp = TempDir::new().unwrap();
    let legacy_db = legacy_tmp.path().join("data").join("parley.db");
    let legacy_storage = Storage::open(legacy_db.clone(), legacy_tmp.path().join("data").join("jobs")).unwrap();
    {
        let conn = rusqlite::Connection::open(&legacy_db).unwrap();
        conn.execute(
            "INSERT INTO rooms (room_id, title, repo_path, base_branch, edit_mode, auto_chat_enabled, auto_chat_max_rounds, write_lock_sticky, archived, created_at, updated_at, last_message_at)
             VALUES ('rm_legacy', 'Legacy Room', '', '', 'isolated', 0, 3, 0, 0, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '')",
            [],
        )
        .unwrap();
    }
    legacy_storage.ensure_room_ux_columns().unwrap();
    let legacy_room = legacy_storage.get_room("rm_legacy").unwrap().unwrap();
    assert_eq!(legacy_room.collab_mode, RoomCollabMode::Discuss);
}

// ---------------------------------------------------------------------------
// 4. Resilient JSON Extraction & Decision Parsing / Fallbacks
// ---------------------------------------------------------------------------

#[test]
fn extract_json_object_handles_fences_prose_and_escaped_braces() {
    assert!(extract_json_object("").is_none());
    assert!(extract_json_object("just plain text without json").is_none());

    let direct = extract_json_object("\u{feff}  {\"action\":\"discuss\"}  ").unwrap();
    assert_eq!(direct["action"], "discuss");

    let fenced = "Here is my decision:\n```json\n{\"action\":\"single\",\"targets\":[\"claude\"],\"reason\":\"Keep {braces} inside string\"}\n```\nThanks!";
    let parsed = extract_json_object(fenced).unwrap();
    assert_eq!(parsed["action"], "single");
    assert_eq!(parsed["reason"], "Keep {braces} inside string");

    let multi = "Ignore earlier draft {\"action\":\"discuss\"} -> final:\n{\"action\":\"parallel_dev\",\"targets\":[\"claude\",\"codex\"]}";
    let last = extract_json_object(multi).unwrap();
    assert_eq!(last["action"], "parallel_dev");
}

#[test]
fn entry_decision_parser_validation_and_fallback() {
    let snap = EntrySnapshot {
        room_id: "rm_1".to_string(),
        room_title: "Feature".to_string(),
        has_repo: true,
        is_git_repo: true,
        edit_mode: RoomEditMode::Isolated,
        auto_chat_enabled: false,
        enabled_vendors: vec![Vendor::Claude, Vendor::Codex],
        user_message: "Stop old task and implement login".to_string(),
        explicit_targets: vec![],
        inflight_turns: vec![InflightTurnSummary {
            vendor: Vendor::Codex,
            msg_id: 12,
            mode: RoomTurnMode::Readonly,
            elapsed_sec: 18,
            prompt_excerpt: "Old exploration".to_string(),
            recent_steps: vec!["Read foo.rs".to_string()],
            partial_output: String::new(),
        }],
        recent_messages: vec![],
        active_skill_hint: None,
    };

    let raw = r#"```json
    {
      "action": "parallel_dev",
      "targets": ["@Claude", "codex", "agy", "claude"],
      "inflight_actions": {
        "codex": "cancel_and_restart",
        "claude": "cancel_and_restart"
      },
      "focus_notes": {
        "claude": "Focus on UI form",
        "agy": "Disabled vendor ignored"
      },
      "reason": "Both can build in parallel worktrees"
    }
    ```"#;

    let dec = parse_entry_decision(raw, &snap).unwrap();
    assert_eq!(dec.action, EntryAction::ParallelDev);
    assert!(dec.allows_write());
    assert_eq!(dec.effective_collab_mode(), RoomCollabMode::ParallelDev);
    // Disabled `agy` and duplicate `claude` stripped.
    assert_eq!(dec.targets, vec![Vendor::Claude, Vendor::Codex]);
    // Only actually in-flight `codex` kept in inflight_actions.
    assert_eq!(dec.inflight_actions.len(), 1);
    assert_eq!(
        dec.inflight_actions.get(&Vendor::Codex),
        Some(&InflightAction::CancelAndRestart)
    );
    // Disabled `agy` stripped from focus_notes.
    assert_eq!(dec.focus_notes.len(), 1);
    assert_eq!(
        dec.focus_notes.get(&Vendor::Claude).map(String::as_str),
        Some("Focus on UI form")
    );

    // Room without bound repo (has_repo=false) uses default workspace / user-named external paths
    // and now preserves ParallelDev / SequentialDev / Single(allow_write=true) without downgrading.
    let mut no_repo_snap = snap.clone();
    no_repo_snap.has_repo = false;
    no_repo_snap.is_git_repo = false;
    let no_repo_parallel = parse_entry_decision(raw, &no_repo_snap).unwrap();
    assert_eq!(no_repo_parallel.action, EntryAction::ParallelDev);
    assert!(no_repo_parallel.allows_write());
    assert_eq!(
        no_repo_parallel.effective_collab_mode(),
        RoomCollabMode::ParallelDev
    );
    assert_eq!(
        no_repo_parallel.reason,
        "Both can build in parallel worktrees"
    );

    let no_repo_seq = parse_entry_decision(
        r#"{"action":"sequential_dev","targets":["claude","codex"],"reason":"relay edits"}"#,
        &no_repo_snap,
    )
    .unwrap();
    assert_eq!(no_repo_seq.action, EntryAction::SequentialDev);
    assert!(no_repo_seq.allows_write());

    // Single action truncates targets to 1 and respects allow_write even when has_repo=false.
    let single_raw =
        r#"{"action":"single","targets":["codex","claude"],"allow_write":true,"reason":"one"}"#;
    let single = parse_entry_decision(single_raw, &snap).unwrap();
    assert_eq!(single.action, EntryAction::Single);
    assert_eq!(single.targets, vec![Vendor::Codex]);
    assert!(single.allows_write());

    let single_no_repo = parse_entry_decision(single_raw, &no_repo_snap).unwrap();
    assert_eq!(single_no_repo.action, EntryAction::Single);
    assert_eq!(single_no_repo.targets, vec![Vendor::Codex]);
    assert!(single_no_repo.allows_write());

    // Malformed reply fails parse; fallback stays read-only with empty inflight_actions.
    assert!(parse_entry_decision("not json at all", &snap).is_err());
    let fb = EntryDecision::fallback(&snap, "timeout");
    assert_eq!(fb.action, EntryAction::Discuss);
    assert!(!fb.allows_write());
    assert!(fb.inflight_actions.is_empty());
    assert_eq!(fb.targets, vec![Vendor::Claude, Vendor::Codex]);
}

#[test]
fn stop_loss_and_handoff_decision_parsers_enforce_safety_bounds() {
    let sl_snap = StopLossSnapshot {
        room_id: "rm_2".to_string(),
        trigger_vendor: Vendor::Claude,
        trigger_msg_id: 40,
        trigger_has_choice_block: true,
        trigger_content_excerpt: "Choose option A or B before proceeding".to_string(),
        inflight_siblings: vec![InflightTurnSummary {
            vendor: Vendor::Agy,
            msg_id: 41,
            mode: RoomTurnMode::Write,
            elapsed_sec: 22,
            prompt_excerpt: "Implement feature".to_string(),
            recent_steps: vec!["Editing main.rs".to_string()],
            partial_output: String::new(),
        }],
        user_message_excerpt: "Implement feature".to_string(),
    };

    // Attempt to cancel trigger_vendor (`claude`) + non-running (`codex`) + valid sibling (`agy`).
    let sl = parse_stop_loss_decision(
        r#"{"cancel_vendors":["claude","codex","agy","agy"],"reason":"Waiting on user choice"}"#,
        &sl_snap,
    )
    .unwrap();
    assert_eq!(sl.cancel_vendors, vec![Vendor::Agy]);
    assert_eq!(sl.reason, "Waiting on user choice");

    // Missing cancel_vendors array must fail rather than silently passing.
    assert!(parse_stop_loss_decision(r#"{"reason":"oops"}"#, &sl_snap).is_err());

    // Handoff targeting quota-blocked Claude safely downgrades to Done.
    let ho_snap = HandoffSnapshot {
        room_id: "rm_2".to_string(),
        has_repo: true,
        collab_mode: RoomCollabMode::Auto,
        current_mode: RoomTurnMode::Write,
        user_requested_readonly: false,
        enabled_vendors: vec![Vendor::Claude, Vendor::Codex, Vendor::Agy],
        current_round: 1,
        max_rounds: 3,
        user_message_excerpt: "Fix bug".to_string(),
        batch_messages: vec![RecentMessageSummary {
            msg_id: 50,
            sender: "codex".to_string(),
            mode: RoomTurnMode::Write,
            status: RoomMessageStatus::Done,
            content_excerpt: "Fixed tests, @claude please review".to_string(),
            mentions: vec![Vendor::Claude],
            has_choice_block: false,
            changed_files: vec!["src/lib.rs".to_string()],
        }],
        recent_messages: vec![],
        blocked_vendors: vec![Vendor::Claude],
    };

    let blocked = parse_handoff_decision(
        r#"{"decision":"handoff","next_vendor":"claude","focus_note":"Review diff","reason":"Need review"}"#,
        &ho_snap,
    )
    .unwrap();
    assert_eq!(blocked.decision, HandoffAction::Done);
    assert_eq!(blocked.next_vendor, None);
    assert_eq!(blocked.blocked_target, Some(Vendor::Claude));

    // Valid handoff to non-blocked vendor succeeds.
    let allowed = parse_handoff_decision(
        r#"{"decision":"handoff","next_vendor":"agy","focus_note":"Run UI check only","reason":"Verify UI"}"#,
        &ho_snap,
    )
    .unwrap();
    assert_eq!(allowed.decision, HandoffAction::Handoff);
    assert_eq!(allowed.next_vendor, Some(Vendor::Agy));
    assert_eq!(allowed.blocked_target, None);
    assert_eq!(allowed.focus_note, "Run UI check only");
}

// ---------------------------------------------------------------------------
// 5. Prompt Construction (Concise, Zero-Tool, UTF-8 Safe Truncation)
// ---------------------------------------------------------------------------

#[test]
fn prompt_builders_include_constraints_and_truncate_utf8_cleanly() {
    let long_cjk = "测试中文内容".repeat(300);
    let entry_snap = EntrySnapshot {
        room_id: "rm_p".to_string(),
        room_title: "测试群聊".to_string(),
        has_repo: true,
        is_git_repo: true,
        edit_mode: RoomEditMode::Isolated,
        auto_chat_enabled: false,
        enabled_vendors: vec![Vendor::Claude, Vendor::Codex, Vendor::Agy],
        user_message: long_cjk.clone(),
        explicit_targets: vec![Vendor::Codex],
        inflight_turns: vec![],
        recent_messages: vec![],
        active_skill_hint: None,
    };
    let (sys_e, usr_e) = build_entry_prompt(&entry_snap);
    assert!(sys_e.contains("Do NOT use any tools"));
    assert!(sys_e.contains("cancel_and_restart"));
    assert!(usr_e.contains("claude, codex, agy"));
    assert!(usr_e.contains('…'));

    let sl_snap = StopLossSnapshot {
        room_id: "rm_p".to_string(),
        trigger_vendor: Vendor::Claude,
        trigger_msg_id: 10,
        trigger_has_choice_block: true,
        trigger_content_excerpt: long_cjk.clone(),
        inflight_siblings: vec![],
        user_message_excerpt: "hi".to_string(),
    };
    let (sys_s, usr_s) = build_stop_loss_prompt(&sl_snap);
    assert!(sys_s.contains("cancel_vendors"));
    assert!(usr_s.contains("has_choice_block=true"));

    let ho_snap = HandoffSnapshot {
        room_id: "rm_p".to_string(),
        has_repo: true,
        collab_mode: RoomCollabMode::Auto,
        current_mode: RoomTurnMode::Readonly,
        user_requested_readonly: false,
        enabled_vendors: vec![Vendor::Claude, Vendor::Codex],
        current_round: 1,
        max_rounds: 3,
        user_message_excerpt: long_cjk,
        batch_messages: vec![],
        recent_messages: vec![],
        blocked_vendors: vec![Vendor::Claude],
    };
    let (sys_h, usr_h) = build_handoff_prompt(&ho_snap);
    assert!(sys_h.contains("ANTI-REWORK"));
    assert!(usr_h.contains("Blocked vendors (cannot select): claude"));
}

// ---------------------------------------------------------------------------
// 6. ArbiterService: Mock Transport, Timeout Fallback, 1-Permit CLI Gate
// ---------------------------------------------------------------------------

struct StaticMockTransport {
    reply: String,
    delay: Duration,
}

impl MockArbiterTransport for StaticMockTransport {
    fn complete<'a>(
        &'a self,
        _system_prompt: String,
        _user_prompt: String,
        _timeout: Duration,
    ) -> ArbiterFuture<'a, Result<String>> {
        let reply = self.reply.clone();
        let delay = self.delay;
        Box::pin(async move {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            Ok(reply)
        })
    }
}

struct CountingClaudeTransport {
    active: Arc<AtomicUsize>,
    max_seen: Arc<AtomicUsize>,
    seen_reqs: Arc<Mutex<Vec<ClaudeArbiterRequest>>>,
    delay: Duration,
}

impl ClaudeArbiterTransport for CountingClaudeTransport {
    fn run_arbiter_turn<'a>(
        &'a self,
        req: ClaudeArbiterRequest,
    ) -> ArbiterFuture<'a, Result<String>> {
        let active = self.active.clone();
        let max_seen = self.max_seen.clone();
        let seen_reqs = self.seen_reqs.clone();
        let delay = self.delay;
        Box::pin(async move {
            let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
            max_seen.fetch_max(cur, Ordering::SeqCst);
            // Scratch dir must exist and be empty.
            assert!(req.scratch_dir.is_dir());
            assert_eq!(std::fs::read_dir(&req.scratch_dir).unwrap().count(), 0);
            seen_reqs.lock().unwrap().push(req);
            tokio::time::sleep(delay).await;
            active.fetch_sub(1, Ordering::SeqCst);
            Ok(r#"{"action":"single","targets":["claude"],"allow_write":false,"reason":"Claude PTY arbiter ok"}"#.to_string())
        })
    }
}

#[tokio::test]
async fn arbiter_service_mock_success_fallback_and_cli_single_permit_serialization() {
    let tmp = TempDir::new().unwrap();
    let mut cfg = ParleyConfig::new(tmp.path().join("home"));
    cfg.arbiter.mode = ArbiterMode::Cli;
    cfg.arbiter.cli = ArbiterCliConfig::default_for_vendor(Vendor::Claude);
    cfg.arbiter.timeout_sec = 3;
    let shared_cfg = Arc::new(RwLock::new(cfg));

    let entry_snap = EntrySnapshot {
        room_id: "rm_s".to_string(),
        room_title: "Test".to_string(),
        has_repo: true,
        is_git_repo: true,
        edit_mode: RoomEditMode::Isolated,
        auto_chat_enabled: false,
        enabled_vendors: vec![Vendor::Claude, Vendor::Codex],
        user_message: "Explain parser".to_string(),
        explicit_targets: vec![],
        inflight_turns: vec![],
        recent_messages: vec![],
        active_skill_hint: None,
    };

    // 1. Valid mock reply -> used_fallback == false (also verifies futures are `Send` inside `tokio::spawn`).
    let svc = ArbiterService::with_mock_transport(
        shared_cfg.clone(),
        Arc::new(StaticMockTransport {
            reply: r#"{"action":"single","targets":["codex"],"allow_write":false,"reason":"quick answer"}"#.to_string(),
            delay: Duration::ZERO,
        }),
    );
    let svc_spawn = svc.clone();
    let snap_spawn = entry_snap.clone();
    let out = tokio::spawn(async move { svc_spawn.decide_entry(&snap_spawn).await })
        .await
        .unwrap();
    assert!(!out.meta.used_fallback);
    assert_eq!(out.decision.action, EntryAction::Single);
    assert_eq!(out.decision.targets, vec![Vendor::Codex]);

    // 2. Malformed mock reply -> safe fallback.
    svc.set_mock_transport(Some(Arc::new(StaticMockTransport {
        reply: "oops not json".to_string(),
        delay: Duration::ZERO,
    })));
    let fb = svc.decide_entry(&entry_snap).await;
    assert!(fb.meta.used_fallback);
    assert!(fb.meta.error.is_some());
    assert_eq!(fb.decision.action, EntryAction::Discuss);

    // 3. Dedicated 1-permit CLI semaphore strictly serializes two concurrent Claude PTY arbiter calls
    //    and reuses a single stable empty `<parley_home>/data/arbiter-cwd` directory (sweeping any
    //    stale Codex `-o` temp file from an earlier crash).
    let home_dir = tmp.path().join("home");
    let expected_cwd = arbiter_cwd_path(&home_dir);
    std::fs::create_dir_all(&expected_cwd).unwrap();
    std::fs::write(expected_cwd.join("arbiter_last_stale.txt"), "stale").unwrap();

    let active = Arc::new(AtomicUsize::new(0));
    let max_seen = Arc::new(AtomicUsize::new(0));
    let seen_reqs = Arc::new(Mutex::new(Vec::new()));
    let cli_svc = ArbiterService::new(
        shared_cfg.clone(),
        Some(Arc::new(CountingClaudeTransport {
            active: active.clone(),
            max_seen: max_seen.clone(),
            seen_reqs: seen_reqs.clone(),
            delay: Duration::from_millis(80),
        })),
    );
    assert_eq!(cli_svc.arbiter_semaphore().available_permits(), 1);

    let (o1, o2) = tokio::join!(
        cli_svc.decide_entry(&entry_snap),
        cli_svc.decide_entry(&entry_snap)
    );
    assert!(!o1.meta.used_fallback);
    assert!(!o2.meta.used_fallback);
    assert_eq!(max_seen.load(Ordering::SeqCst), 1);
    let reqs = seen_reqs.lock().unwrap();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].model, "haiku");
    assert_eq!(reqs[0].effort, "low");
    // Both turns must share the single stable `<parley_home>/data/arbiter-cwd` directory,
    // never creating per-call random UUID `arbiter-scratch/<uuid>` directories.
    assert_eq!(reqs[0].scratch_dir, expected_cwd);
    assert_eq!(reqs[1].scratch_dir, expected_cwd);
    assert!(reqs[0].cancel.is_some());
    assert!(expected_cwd.is_dir());
    assert_eq!(std::fs::read_dir(&expected_cwd).unwrap().count(), 0);
    assert!(!home_dir.join("data").join("arbiter-scratch").exists());

    // 4. Without ClaudeArbiterTransport attached, Claude CLI arbiter NEVER spawns `claude -p` and safely falls back.
    let no_transport_svc = ArbiterService::new(shared_cfg, None);
    let no_tr_out = no_transport_svc.decide_entry(&entry_snap).await;
    assert!(no_tr_out.meta.used_fallback);
    assert!(no_tr_out
        .meta
        .error
        .as_deref()
        .unwrap_or("")
        .contains("Claude interactive PTY arbiter transport"));
}

// ---------------------------------------------------------------------------
// 7. External HTTP API Client (OpenAI-compat, Gemini, Anthropic) via Local Mock Server
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct CapturedHttpReq {
    request_line: String,
    headers: HashMap<String, String>,
    body: String,
}

fn spawn_single_http_mock(
    status_line: &'static str,
    response_body: String,
) -> (u16, Arc<Mutex<Option<CapturedHttpReq>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let captured = Arc::new(Mutex::new(None));
    let cap_clone = captured.clone();

    std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            let mut header_end = None;
            let mut content_len = 0usize;

            loop {
                match stream.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        raw.extend_from_slice(&buf[..n]);
                        if header_end.is_none() {
                            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                                header_end = Some(pos + 4);
                                let hdr_text = String::from_utf8_lossy(&raw[..pos]);
                                for line in hdr_text.lines().skip(1) {
                                    if let Some((k, v)) = line.split_once(':') {
                                        if k.trim().eq_ignore_ascii_case("content-length") {
                                            content_len = v.trim().parse().unwrap_or(0);
                                        }
                                    }
                                }
                            }
                        }
                        if let Some(end) = header_end {
                            if raw.len() >= end + content_len {
                                break;
                            }
                        }
                    }
                    Err(_) => break,
                }
            }

            if let Some(end) = header_end {
                let hdr_text = String::from_utf8_lossy(&raw[..end - 4]);
                let mut lines = hdr_text.lines();
                let request_line = lines.next().unwrap_or("").to_string();
                let mut headers = HashMap::new();
                for line in lines {
                    if let Some((k, v)) = line.split_once(':') {
                        headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                    }
                }
                let body = String::from_utf8_lossy(&raw[end..]).to_string();
                *cap_clone.lock().unwrap() = Some(CapturedHttpReq {
                    request_line,
                    headers,
                    body,
                });
            }

            let resp = format!(
                "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                response_body.len(),
                response_body
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
    });

    (port, captured)
}

#[cfg(windows)]
#[tokio::test]
async fn external_api_client_supports_openai_gemini_anthropic_and_test_connection() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("api-home");

    // 1. OpenAI-compatible
    let (port_oai, cap_oai) = spawn_single_http_mock(
        "200 OK",
        r#"{"choices":[{"message":{"content":"{\"ok\":true}"}}]}"#.to_string(),
    );
    let oai_cfg = ArbiterConfig {
        mode: ArbiterMode::Api,
        api: ArbiterApiConfig {
            provider: ArbiterApiProvider::OpenAiCompat,
            base_url: format!("http://127.0.0.1:{port_oai}/v1"),
            model: "gpt-4o-mini".to_string(),
        },
        timeout_sec: 10,
        ..Default::default()
    };
    let oai_res = test_arbiter_connection(&home, &oai_cfg, Some("sk-oai-test"), None, None, None).await;
    assert!(oai_res.ok, "OpenAI test failed: {oai_res:?}");
    let req_oai = cap_oai.lock().unwrap().clone().unwrap();
    assert!(req_oai.request_line.starts_with("POST /v1/chat/completions "));
    assert_eq!(
        req_oai.headers.get("authorization").map(String::as_str),
        Some("Bearer sk-oai-test")
    );
    assert!(req_oai.body.contains("\"gpt-4o-mini\""));

    // 2. Gemini (verifies `x-goog-api-key`, `maxOutputTokens: 2048`, `thinkingBudget: 0` on
    //    `gemini-2.5-flash`, and skipping `thought: true` parts)
    let (port_gem, cap_gem) = spawn_single_http_mock(
        "200 OK",
        r#"{"candidates":[{"content":{"parts":[{"thought":true,"text":"thinking..."},{"text":"{\"ok\":true}"}]}}]}"#.to_string(),
    );
    let gem_cfg = ArbiterConfig {
        mode: ArbiterMode::Api,
        api: ArbiterApiConfig {
            provider: ArbiterApiProvider::Gemini,
            base_url: format!("http://127.0.0.1:{port_gem}/v1beta"),
            model: "gemini-2.5-flash".to_string(),
        },
        timeout_sec: 10,
        ..Default::default()
    };
    let gem_res = test_arbiter_connection(&home, &gem_cfg, Some("AIza-test-key"), None, None, None).await;
    assert!(gem_res.ok, "Gemini test failed: {gem_res:?}");
    let req_gem = cap_gem.lock().unwrap().clone().unwrap();
    assert!(req_gem
        .request_line
        .starts_with("POST /v1beta/models/gemini-2.5-flash:generateContent "));
    assert_eq!(
        req_gem.headers.get("x-goog-api-key").map(String::as_str),
        Some("AIza-test-key")
    );
    assert!(!req_gem.request_line.contains("AIza-test-key"));
    assert_eq!(gem_res.raw_reply_excerpt, "{\"ok\":true}");
    let gem_body: serde_json::Value = serde_json::from_str(&req_gem.body).unwrap();
    assert_eq!(gem_body["generationConfig"]["maxOutputTokens"], 2048);
    assert_eq!(
        gem_body["generationConfig"]["thinkingConfig"]["thinkingBudget"],
        0
    );

    // 2b. Non-flash Gemini model (`gemini-2.5-pro`) raises `maxOutputTokens` to 2048 without
    //     sending `thinkingBudget: 0` (which `gemini-2.5-pro` rejects).
    let (port_gem_pro, cap_gem_pro) = spawn_single_http_mock(
        "200 OK",
        r#"{"candidates":[{"content":{"parts":[{"text":"{\"ok\":true}"}]}}]}"#.to_string(),
    );
    let gem_pro_cfg = ArbiterConfig {
        mode: ArbiterMode::Api,
        api: ArbiterApiConfig {
            provider: ArbiterApiProvider::Gemini,
            base_url: format!("http://127.0.0.1:{port_gem_pro}/v1beta"),
            model: "gemini-2.5-pro".to_string(),
        },
        timeout_sec: 10,
        ..Default::default()
    };
    let gem_pro_res =
        test_arbiter_connection(&home, &gem_pro_cfg, Some("AIza-test-key"), None, None, None).await;
    assert!(gem_pro_res.ok, "Gemini pro test failed: {gem_pro_res:?}");
    let req_gem_pro = cap_gem_pro.lock().unwrap().clone().unwrap();
    let gem_pro_body: serde_json::Value = serde_json::from_str(&req_gem_pro.body).unwrap();
    assert_eq!(gem_pro_body["generationConfig"]["maxOutputTokens"], 2048);
    assert!(gem_pro_body["generationConfig"].get("thinkingConfig").is_none());

    // 2c. Malformed API URL with `?key=...` never leaks query secret in `parse_api_url` errors.
    let bad_url_cfg = ArbiterConfig {
        mode: ArbiterMode::Api,
        api: ArbiterApiConfig {
            provider: ArbiterApiProvider::Gemini,
            base_url: "generativelanguage.googleapis.com/v1beta?key=AIzaQueryMustNotLeak"
                .to_string(),
            model: "gemini-2.5-flash".to_string(),
        },
        timeout_sec: 10,
        ..Default::default()
    };
    let bad_url_res =
        test_arbiter_connection(&home, &bad_url_cfg, Some("AIza-other"), None, None, None).await;
    assert!(!bad_url_res.ok);
    assert!(
        !bad_url_res.message.contains("AIzaQueryMustNotLeak"),
        "query secret leaked in parse_api_url error: {}",
        bad_url_res.message
    );
    assert!(!bad_url_res.message.contains("?key="));

    // 3. Anthropic (verifies `x-api-key` and `anthropic-version`, plus DPAPI key load via ArbiterService)
    save_arbiter_api_key(&home, "sk-ant-dpapi-secret").unwrap();
    let (port_ant, cap_ant) = spawn_single_http_mock(
        "200 OK",
        r#"{"content":[{"type":"text","text":"{\"ok\":true}"}]}"#.to_string(),
    );
    let mut parley_cfg = ParleyConfig::new(home.clone());
    parley_cfg.arbiter = ArbiterConfig {
        mode: ArbiterMode::Api,
        api: ArbiterApiConfig {
            provider: ArbiterApiProvider::Anthropic,
            base_url: format!("http://127.0.0.1:{port_ant}/v1"),
            model: "claude-haiku-4-5".to_string(),
        },
        timeout_sec: 10,
        ..Default::default()
    };
    let svc = ArbiterService::new(Arc::new(RwLock::new(parley_cfg)), None);
    let ant_res = svc.test_connection(None).await;
    assert!(ant_res.ok, "Anthropic test failed: {ant_res:?}");
    let req_ant = cap_ant.lock().unwrap().clone().unwrap();
    assert!(req_ant.request_line.starts_with("POST /v1/messages "));
    assert_eq!(
        req_ant.headers.get("x-api-key").map(String::as_str),
        Some("sk-ant-dpapi-secret")
    );
    assert_eq!(
        req_ant.headers.get("anthropic-version").map(String::as_str),
        Some("2023-06-01")
    );

    // 4. HTTP 401 whose upstream JSON echoes the submitted API key returns ok=false with `<redacted>` (never leaks api_key).
    let (port_err, _) = spawn_single_http_mock(
        "401 Unauthorized",
        r#"{"error":{"message":"Incorrect API key provided: sk-secret-must-not-leak. You can find your API key in settings."}}"#.to_string(),
    );
    let err_res = svc
        .test_connection(Some(ArbiterTestRequest {
            mode: Some(ArbiterMode::Api),
            api: Some(ArbiterApiConfig {
                provider: ArbiterApiProvider::OpenAiCompat,
                base_url: format!("http://127.0.0.1:{port_err}/v1"),
                model: "gpt-4o-mini".to_string(),
            }),
            api_key: Some("sk-secret-must-not-leak".to_string()),
            ..Default::default()
        }))
        .await;
    assert!(!err_res.ok);
    assert!(err_res.message.contains("HTTP 401"));
    assert!(err_res.message.contains("Incorrect API key provided"));
    assert!(
        err_res.message.contains("<redacted>"),
        "expected echoed key to be replaced with <redacted>, got: {}",
        err_res.message
    );
    assert!(
        !err_res.message.contains("sk-secret-must-not-leak"),
        "echoed API key leaked in error message: {}",
        err_res.message
    );

    // 5. Raw non-JSON HTTP 400 echoing the key near the truncation boundary also scrubs before truncating.
    let (port_err_raw, _) = spawn_single_http_mock(
        "400 Bad Request",
        format!("{}sk-secret-must-not-leak trailing", "x".repeat(170)),
    );
    let raw_err_res = svc
        .test_connection(Some(ArbiterTestRequest {
            mode: Some(ArbiterMode::Api),
            api: Some(ArbiterApiConfig {
                provider: ArbiterApiProvider::OpenAiCompat,
                base_url: format!("http://127.0.0.1:{port_err_raw}/v1"),
                model: "gpt-4o-mini".to_string(),
            }),
            api_key: Some("sk-secret-must-not-leak".to_string()),
            ..Default::default()
        }))
        .await;
    assert!(!raw_err_res.ok);
    assert!(raw_err_res.message.contains("HTTP 400"));
    assert!(
        !raw_err_res.message.contains("sk-secret"),
        "half-truncated API key leaked: {}",
        raw_err_res.message
    );

    // Verify ArbiterTestRequest Debug redacts api_key as well.
    let req_dbg = format!(
        "{:?}",
        ArbiterTestRequest {
            api_key: Some("sk-secret-must-not-leak".to_string()),
            ..Default::default()
        }
    );
    assert!(!req_dbg.contains("sk-secret-must-not-leak"));
    assert!(req_dbg.contains("<redacted>"));
}

// ---------------------------------------------------------------------------
// 8. Audit Fix Regression Tests (Config Migration, Vendor/Provider Reset,
//    Semaphore Teardown Lifetime, CLI Flags, Scrubbing, JSON & Decision Guards)
// ---------------------------------------------------------------------------

#[test]
fn config_version_v2_migrates_legacy_agy_rollover_and_resets_vendor_provider_defaults() {
    let tmp = TempDir::new().unwrap();

    // 1. Legacy unversioned config.toml with old default 0.85 migrates to 0.0 (native).
    let legacy_home = tmp.path().join("legacy-085");
    std::fs::create_dir_all(&legacy_home).unwrap();
    std::fs::write(
        legacy_home.join("config.toml"),
        "[runtime]\nagy_auto_rollover_ratio = 0.85\n",
    )
    .unwrap();
    let migrated = ParleyConfig::new(legacy_home.clone());
    assert_eq!(migrated.agy_auto_rollover_ratio, 0.0);

    // 1b. Legacy config_version = 1 with 0.8505 (within 1e-3) also migrates to 0.0.
    let legacy_v1 = tmp.path().join("legacy-v1");
    std::fs::create_dir_all(&legacy_v1).unwrap();
    std::fs::write(
        legacy_v1.join("config.toml"),
        "[runtime]\nconfig_version = 1\nagy_auto_rollover_ratio = 0.8505\n",
    )
    .unwrap();
    assert_eq!(ParleyConfig::new(legacy_v1).agy_auto_rollover_ratio, 0.0);

    // 1c. Legacy config.toml with explicit non-0.85 ratio (e.g. 0.72) is preserved.
    let legacy_custom = tmp.path().join("legacy-custom");
    std::fs::create_dir_all(&legacy_custom).unwrap();
    std::fs::write(
        legacy_custom.join("config.toml"),
        "[runtime]\nagy_auto_rollover_ratio = 0.72\n",
    )
    .unwrap();
    assert!((ParleyConfig::new(legacy_custom).agy_auto_rollover_ratio - 0.72).abs() < 1e-4);

    // 1d. Saving writes `config_version = 3` under `[runtime]`, and an explicit 0.85 in a v3
    //     config is preserved without re-migrating.
    assert_eq!(CURRENT_GLOBAL_CONFIG_VERSION, 3);
    let v3_home = tmp.path().join("v3-home");
    let mut v3_cfg = ParleyConfig::new(v3_home.clone());
    assert_eq!(v3_cfg.arbiter.timeout_sec, 30);
    v3_cfg.agy_auto_rollover_ratio = 0.85;
    v3_cfg.save_global_overrides().unwrap();
    let v3_toml = std::fs::read_to_string(v3_cfg.global_config_path()).unwrap();
    assert!(
        v3_toml.contains(&format!(
            "config_version = {CURRENT_GLOBAL_CONFIG_VERSION}"
        )),
        "expected config_version = {CURRENT_GLOBAL_CONFIG_VERSION} in config.toml:\n{v3_toml}"
    );
    let v3_reloaded = ParleyConfig::new(v3_home);
    assert!((v3_reloaded.agy_auto_rollover_ratio - 0.85).abs() < 1e-4);
    assert_eq!(v3_reloaded.arbiter.timeout_sec, 30);

    // 1e. Safe v2 -> v3 migration:
    //     - v2 config with uneditable legacy `timeout_sec = 15` migrates to 30s.
    //     - v2 config with explicit `agy_auto_rollover_ratio = 0.85` MUST still be preserved
    //       (guard is `config_version < 2`, NOT `< CURRENT_GLOBAL_CONFIG_VERSION`).
    let v2_legacy_timeout = tmp.path().join("v2-legacy-timeout");
    std::fs::create_dir_all(&v2_legacy_timeout).unwrap();
    std::fs::write(
        v2_legacy_timeout.join("config.toml"),
        "[runtime]\nconfig_version = 2\nagy_auto_rollover_ratio = 0.85\n\n[arbiter]\nmode = \"cli\"\ntimeout_sec = 15\n",
    )
    .unwrap();
    let v2_migrated = ParleyConfig::new(v2_legacy_timeout);
    assert_eq!(
        v2_migrated.arbiter.timeout_sec, 30,
        "v2 timeout_sec=15 must migrate to 30"
    );
    assert!(
        (v2_migrated.agy_auto_rollover_ratio - 0.85).abs() < 1e-4,
        "explicit v2 agy_auto_rollover_ratio=0.85 must NOT be wiped by v2->v3 bump"
    );

    // 1f. v2 config with explicit non-15 timeout (e.g. 20s) is preserved verbatim.
    let v2_custom_timeout = tmp.path().join("v2-custom-timeout");
    std::fs::create_dir_all(&v2_custom_timeout).unwrap();
    std::fs::write(
        v2_custom_timeout.join("config.toml"),
        "[runtime]\nconfig_version = 2\n\n[arbiter]\nmode = \"cli\"\ntimeout_sec = 20\n",
    )
    .unwrap();
    assert_eq!(ParleyConfig::new(v2_custom_timeout).arbiter.timeout_sec, 20);

    // 1g. v3 config with explicit `timeout_sec = 15` is preserved verbatim (user chose 15s preset).
    let v3_explicit_15 = tmp.path().join("v3-explicit-15");
    std::fs::create_dir_all(&v3_explicit_15).unwrap();
    std::fs::write(
        v3_explicit_15.join("config.toml"),
        "[runtime]\nconfig_version = 3\n\n[arbiter]\nmode = \"cli\"\ntimeout_sec = 15\n",
    )
    .unwrap();
    assert_eq!(ParleyConfig::new(v3_explicit_15).arbiter.timeout_sec, 15);

    // 1h. v2 config (`timeout_sec = 15`) -> loads migrated 30 -> user explicitly selects 15 via
    //     `apply_arbiter_update(timeout_sec: Some(15))` -> `save_global_overrides()` writes v3 ->
    //     reloads as 15 (must NOT re-migrate to 30).
    let v2_roundtrip_15 = tmp.path().join("v2-roundtrip-15");
    std::fs::create_dir_all(&v2_roundtrip_15).unwrap();
    std::fs::write(
        v2_roundtrip_15.join("config.toml"),
        "[runtime]\nconfig_version = 2\n\n[arbiter]\nmode = \"cli\"\ntimeout_sec = 15\n",
    )
    .unwrap();
    let mut rt_cfg = ParleyConfig::new(v2_roundtrip_15.clone());
    assert_eq!(rt_cfg.arbiter.timeout_sec, 30);
    rt_cfg
        .apply_arbiter_update(ArbiterConfigUpdate {
            timeout_sec: Some(15),
            ..Default::default()
        })
        .unwrap();
    rt_cfg.save_global_overrides().unwrap();
    let rt_reloaded = ParleyConfig::new(v2_roundtrip_15);
    assert_eq!(rt_reloaded.arbiter.timeout_sec, 15);

    // 1i. Unversioned legacy config with BOTH `agy_auto_rollover_ratio = 0.85` AND
    //     `[arbiter] timeout_sec = 15` migrates BOTH to `0.0` and `30`.
    let unversioned_both = tmp.path().join("unversioned-both");
    std::fs::create_dir_all(&unversioned_both).unwrap();
    std::fs::write(
        unversioned_both.join("config.toml"),
        "[runtime]\nagy_auto_rollover_ratio = 0.85\n\n[arbiter]\nmode = \"cli\"\ntimeout_sec = 15\n",
    )
    .unwrap();
    let unv_loaded = ParleyConfig::new(unversioned_both);
    assert_eq!(unv_loaded.agy_auto_rollover_ratio, 0.0);
    assert_eq!(unv_loaded.arbiter.timeout_sec, 30);

    // 2. Switching `arbiter.cli.vendor` / `arbiter.api.provider` in `apply_arbiter_update` resets
    //    stale cross-vendor models and URLs to the new vendor/provider defaults.
    let mut cfg = ParleyConfig::new(tmp.path().join("switch-update"));
    assert_eq!(cfg.arbiter.cli.vendor, Vendor::Agy);
    assert_eq!(cfg.arbiter.cli.model, "gemini-4-carbon-low");

    cfg.apply_arbiter_update(ArbiterConfigUpdate {
        cli: Some(ArbiterCliConfigUpdate {
            vendor: Some(Vendor::Claude),
            model: None,
            effort: None,
        }),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(cfg.arbiter.cli, ArbiterCliConfig::default_for_vendor(Vendor::Claude));

    // Explicit model with new vendor resets stale Claude effort ("low") to Agy default ("").
    cfg.apply_arbiter_update(ArbiterConfigUpdate {
        cli: Some(ArbiterCliConfigUpdate {
            vendor: Some(Vendor::Agy),
            model: Some("gemini-4-neon-xhigh".to_string()),
            effort: None,
        }),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(cfg.arbiter.cli.vendor, Vendor::Agy);
    assert_eq!(cfg.arbiter.cli.model, "gemini-4-neon-xhigh");
    assert_eq!(cfg.arbiter.cli.effort, "");

    // Switch API provider with omitted base_url/model -> resets to Gemini defaults.
    cfg.apply_arbiter_update(ArbiterConfigUpdate {
        api: Some(ArbiterApiConfigUpdate {
            provider: Some(ArbiterApiProvider::Gemini),
            base_url: None,
            model: None,
            api_key: None,
        }),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(
        cfg.arbiter.api,
        ArbiterApiConfig::default_for_provider(ArbiterApiProvider::Gemini)
    );

    // Switch API provider while carrying stale built-in defaults of another provider -> resets!
    cfg.apply_arbiter_update(ArbiterConfigUpdate {
        api: Some(ArbiterApiConfigUpdate {
            provider: Some(ArbiterApiProvider::Anthropic),
            base_url: Some(ArbiterApiProvider::Gemini.default_base_url().to_string()),
            model: Some(ArbiterApiProvider::Gemini.default_model().to_string()),
            api_key: None,
        }),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(
        cfg.arbiter.api,
        ArbiterApiConfig::default_for_provider(ArbiterApiProvider::Anthropic)
    );

    // Switch API provider with explicit custom URL/model -> applies custom overrides.
    cfg.apply_arbiter_update(ArbiterConfigUpdate {
        api: Some(ArbiterApiConfigUpdate {
            provider: Some(ArbiterApiProvider::OpenAiCompat),
            base_url: Some("https://relay.example.com/v1/".to_string()),
            model: Some("my-custom-fast".to_string()),
            api_key: None,
        }),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(cfg.arbiter.api.provider, ArbiterApiProvider::OpenAiCompat);
    assert_eq!(cfg.arbiter.api.base_url, "https://relay.example.com/v1");
    assert_eq!(cfg.arbiter.api.model, "my-custom-fast");

    // 3. Same vendor/provider reset applies in `load_global_overrides` for partial config.toml.
    let partial_home = tmp.path().join("partial-toml");
    std::fs::create_dir_all(&partial_home).unwrap();
    std::fs::write(
        partial_home.join("config.toml"),
        "[arbiter]\nmode = \"cli\"\n\n[arbiter.cli]\nvendor = \"codex\"\n\n[arbiter.api]\nprovider = \"gemini\"\n",
    )
    .unwrap();
    let partial_loaded = ParleyConfig::new(partial_home);
    assert_eq!(
        partial_loaded.arbiter.cli,
        ArbiterCliConfig::default_for_vendor(Vendor::Codex)
    );
    assert_eq!(
        partial_loaded.arbiter.api,
        ArbiterApiConfig::default_for_provider(ArbiterApiProvider::Gemini)
    );

    let stale_toml_home = tmp.path().join("stale-toml");
    std::fs::create_dir_all(&stale_toml_home).unwrap();
    std::fs::write(
        stale_toml_home.join("config.toml"),
        "[arbiter.api]\nprovider = \"anthropic\"\nbase_url = \"https://api.openai.com/v1\"\nmodel = \"gpt-4o-mini\"\n",
    )
    .unwrap();
    let stale_loaded = ParleyConfig::new(stale_toml_home);
    assert_eq!(
        stale_loaded.arbiter.api,
        ArbiterApiConfig::default_for_provider(ArbiterApiProvider::Anthropic)
    );
}

#[tokio::test]
async fn cli_arbiter_holds_semaphore_through_cancel_teardown_and_shares_sem_in_test_connection() {
    struct SlowTeardownClaudeTransport {
        active: Arc<AtomicUsize>,
        max_seen: Arc<AtomicUsize>,
        saw_cancel: Arc<AtomicBool>,
        first_teardown_done: Arc<AtomicBool>,
        second_started_after_teardown: Arc<AtomicBool>,
        call_no: Arc<AtomicUsize>,
    }

    impl ClaudeArbiterTransport for SlowTeardownClaudeTransport {
        fn run_arbiter_turn<'a>(
            &'a self,
            req: ClaudeArbiterRequest,
        ) -> ArbiterFuture<'a, Result<String>> {
            let active = self.active.clone();
            let max_seen = self.max_seen.clone();
            let saw_cancel = self.saw_cancel.clone();
            let first_teardown_done = self.first_teardown_done.clone();
            let second_started_after_teardown = self.second_started_after_teardown.clone();
            let idx = self.call_no.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_seen.fetch_max(cur, Ordering::SeqCst);
                if idx == 0 {
                    // Wait until caller timeout/drop flips `req.cancel`, then simulate slow
                    // child teardown + `pool.shutdown_all()` (250ms).
                    let cancel = req.cancel.expect("ClaudeArbiterRequest must pass cancel flag");
                    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
                    while !cancel.load(Ordering::SeqCst) && tokio::time::Instant::now() < deadline {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    saw_cancel.store(cancel.load(Ordering::SeqCst), Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    first_teardown_done.store(true, Ordering::SeqCst);
                    active.fetch_sub(1, Ordering::SeqCst);
                    Err(ParleyError::Runner("cancelled".into()))
                } else {
                    second_started_after_teardown
                        .store(first_teardown_done.load(Ordering::SeqCst), Ordering::SeqCst);
                    active.fetch_sub(1, Ordering::SeqCst);
                    Ok(r#"{"ok":true}"#.to_string())
                }
            })
        }
    }

    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("sem-home");
    let mut cfg = ParleyConfig::new(home.clone());
    cfg.arbiter.mode = ArbiterMode::Cli;
    cfg.arbiter.cli = ArbiterCliConfig::default_for_vendor(Vendor::Claude);
    cfg.arbiter.timeout_sec = 5;
    let arb_cfg = cfg.arbiter.clone();
    let shared_cfg = Arc::new(RwLock::new(cfg.clone()));

    let active = Arc::new(AtomicUsize::new(0));
    let max_seen = Arc::new(AtomicUsize::new(0));
    let saw_cancel = Arc::new(AtomicBool::new(false));
    let first_teardown_done = Arc::new(AtomicBool::new(false));
    let second_started_after_teardown = Arc::new(AtomicBool::new(false));

    let transport: Arc<dyn ClaudeArbiterTransport> = Arc::new(SlowTeardownClaudeTransport {
        active: active.clone(),
        max_seen: max_seen.clone(),
        saw_cancel: saw_cancel.clone(),
        first_teardown_done: first_teardown_done.clone(),
        second_started_after_teardown: second_started_after_teardown.clone(),
        call_no: Arc::new(AtomicUsize::new(0)),
    });

    let svc = ArbiterService::new(shared_cfg, Some(transport.clone()));
    let entry_snap = EntrySnapshot {
        room_id: "rm_sem".to_string(),
        room_title: "Sem".to_string(),
        has_repo: false,
        is_git_repo: false,
        edit_mode: RoomEditMode::Isolated,
        auto_chat_enabled: false,
        enabled_vendors: vec![Vendor::Claude],
        user_message: "hello".to_string(),
        explicit_targets: vec![],
        inflight_turns: vec![],
        recent_messages: vec![],
        active_skill_hint: None,
    };

    // Abort/drop the first decide_entry mid-flight (simulating timeout / stop_room cancellation).
    let timed_out = tokio::time::timeout(Duration::from_millis(80), svc.decide_entry(&entry_snap))
        .await
        .is_err();
    assert!(timed_out);

    // Permit MUST stay held (0 available) while slow teardown is still running!
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(
        saw_cancel.load(Ordering::SeqCst),
        "dropping decide_entry must flip ClaudeArbiterRequest.cancel immediately"
    );
    assert!(
        !first_teardown_done.load(Ordering::SeqCst),
        "first teardown should still be in progress"
    );
    assert_eq!(
        svc.arbiter_semaphore().available_permits(),
        0,
        "arbiter_sem permit MUST NOT be released early before child teardown completes!"
    );

    // A concurrent standalone `test_arbiter_connection` sharing `svc.arbiter_semaphore()` must
    // block until the first call's teardown completes, keeping max concurrency strictly == 1.
    let shared_sem = svc.arbiter_semaphore();
    let test_res = test_arbiter_connection(
        &home,
        &arb_cfg,
        None,
        Some(&transport),
        Some(&cfg),
        Some(&shared_sem),
    )
    .await;
    assert!(test_res.ok, "second call should succeed after teardown: {test_res:?}");
    assert!(
        second_started_after_teardown.load(Ordering::SeqCst),
        "second CLI arbiter call started BEFORE first teardown finished!"
    );
    assert_eq!(max_seen.load(Ordering::SeqCst), 1);
    assert_eq!(svc.arbiter_semaphore().available_permits(), 1);
}

#[test]
fn codex_agy_and_curl_arbiter_argv_hardening_and_secret_scrubbing() {
    // 1. Codex CLI arbiter disables hooks, desktop notify, and mcp_servers.
    let codex_cfg = ArbiterCliConfig::default_for_vendor(Vendor::Codex);
    let codex_argv = build_codex_arbiter_argv(
        "codex.exe".to_string(),
        &codex_cfg,
        Path::new("C:\\tmp\\arbiter_last_123.txt"),
        "Return strict JSON",
    )
    .unwrap();
    assert!(
        codex_argv.windows(2).any(|w| w == ["--disable", "hooks"]),
        "missing --disable hooks: {codex_argv:?}"
    );
    assert!(
        codex_argv.windows(2).any(|w| w == ["-c", "notify=[]"]),
        "missing -c notify=[]: {codex_argv:?}"
    );
    assert!(
        codex_argv.windows(2).any(|w| w == ["-c", "mcp_servers={}"]),
        "missing -c mcp_servers={{}}: {codex_argv:?}"
    );
    assert!(codex_argv.iter().any(|a| a == "--ephemeral"));

    // 2. Agy CLI arbiter aligns `--print-timeout` with `remaining` (no 5s floor) and enables `--sandbox`.
    let agy_cfg = ArbiterCliConfig::default_for_vendor(Vendor::Agy);
    let agy_argv_2s =
        build_agy_arbiter_argv("agy.exe".to_string(), &agy_cfg, Duration::from_secs(2));
    assert!(
        agy_argv_2s.windows(2).any(|w| w == ["--print-timeout", "2s"]),
        "expected aligned 2s print-timeout: {agy_argv_2s:?}"
    );
    assert!(
        agy_argv_2s.iter().any(|a| a == "--sandbox"),
        "missing --sandbox on agy arbiter argv: {agy_argv_2s:?}"
    );
    assert!(agy_argv_2s.windows(2).any(|w| w == ["--mode", "plan"]));
    assert!(agy_argv_2s.iter().any(|a| a == "--disable-slash-commands"));

    let agy_argv_subsec =
        build_agy_arbiter_argv("agy.exe".to_string(), &agy_cfg, Duration::from_millis(500));
    assert!(agy_argv_subsec
        .windows(2)
        .any(|w| w == ["--print-timeout", "1s"]));

    // 3. Curl SOCKS5 fallback enforces `--max-filesize 1048576` and `-K -`.
    let curl_argv = build_curl_arbiter_argv(Path::new("curl.exe"), Duration::from_secs(8));
    assert!(curl_argv
        .windows(2)
        .any(|w| w == ["--max-filesize", "1048576"]));
    assert!(curl_argv.windows(2).any(|w| w == ["-K", "-"]));
    assert!(curl_argv
        .windows(2)
        .any(|w| w == ["--write-out", r"\n%{http_code}"]));

    // 4. Secret scrubbing removes proxy userinfo, query secrets, and API keys.
    let raw_err = "curl: (5) Unsupported proxy syntax in 'socks5://proxyuser:ProxyPassSecret999@127.0.0.1:1080' calling https://generativelanguage.googleapis.com/v1beta/m?key=AIzaQuerySecret&alt=json with sk-api-key-999";
    let scrubbed = scrub_arbiter_text(raw_err, Some("sk-api-key-999"));
    assert!(!scrubbed.contains("ProxyPassSecret999"), "proxy pass leaked: {scrubbed}");
    assert!(!scrubbed.contains("proxyuser"), "proxy user leaked: {scrubbed}");
    assert!(!scrubbed.contains("AIzaQuerySecret"), "query key leaked: {scrubbed}");
    assert!(!scrubbed.contains("sk-api-key-999"), "api key leaked: {scrubbed}");
    assert!(scrubbed.contains("socks5://<redacted>@127.0.0.1:1080"));
    assert!(scrubbed.contains("?key=<redacted>&alt=json"));
}

#[test]
fn resilient_json_extraction_and_schema_key_selection() {
    // 1. Leading prose with unmatched `{` resumes scanning at subsequent `{`.
    let stray_open = "User quoted fn foo() { so route to Claude:\n{\"action\":\"single\",\"targets\":[\"claude\"],\"reason\":\"ok\"}";
    let val = extract_json_object(stray_open).expect("must recover JSON after stray `{`");
    assert_eq!(val["action"], "single");

    // 2. Trailing prose with `{}` does not shadow the decision object.
    let trailing_empty = "{\"action\":\"single\",\"targets\":[\"claude\"],\"reason\":\"ok\"}\nNote: focus_notes is {}.";
    let val2 = extract_json_object(trailing_empty).expect("must skip trailing `{}`");
    assert_eq!(val2["action"], "single");

    // 3. Decision parsers prefer the last valid JSON object containing their expected schema key
    //    even when trailing prose contains another non-empty JSON object.
    let entry_snap = EntrySnapshot {
        room_id: "rm_j".to_string(),
        room_title: "JSON".to_string(),
        has_repo: true,
        is_git_repo: true,
        edit_mode: RoomEditMode::Isolated,
        auto_chat_enabled: false,
        enabled_vendors: vec![Vendor::Claude, Vendor::Codex],
        user_message: "fix".to_string(),
        explicit_targets: vec![],
        inflight_turns: vec![],
        recent_messages: vec![],
        active_skill_hint: None,
    };
    let entry_raw = "Leading { fn bar() {\n{\"action\":\"single\",\"targets\":[\"codex\"],\"allow_write\":true,\"reason\":\"ok\"}\nDebug metadata: {\"ignored\":true} and {}";
    let entry_dec = parse_entry_decision(entry_raw, &entry_snap).unwrap();
    assert_eq!(entry_dec.action, EntryAction::Single);
    assert_eq!(entry_dec.targets, vec![Vendor::Codex]);
    assert!(entry_dec.allows_write());

    let sl_snap = StopLossSnapshot {
        room_id: "rm_j".to_string(),
        trigger_vendor: Vendor::Claude,
        trigger_msg_id: 1,
        trigger_has_choice_block: true,
        trigger_content_excerpt: "Pick A or B".to_string(),
        inflight_siblings: vec![InflightTurnSummary {
            vendor: Vendor::Agy,
            msg_id: 2,
            mode: RoomTurnMode::Readonly,
            elapsed_sec: 5,
            prompt_excerpt: "p".to_string(),
            recent_steps: vec![],
            partial_output: String::new(),
        }],
        user_message_excerpt: "u".to_string(),
    };
    let sl_raw = "Quote { \"unclosed\n{\"cancel_vendors\":[\"agy\"],\"reason\":\"redundant\"}\nExtra: {\"foo\":1}";
    let sl_dec = parse_stop_loss_decision(sl_raw, &sl_snap).unwrap();
    assert_eq!(sl_dec.cancel_vendors, vec![Vendor::Agy]);

    let ho_snap = HandoffSnapshot {
        room_id: "rm_j".to_string(),
        has_repo: true,
        collab_mode: RoomCollabMode::Auto,
        current_mode: RoomTurnMode::Write,
        user_requested_readonly: false,
        enabled_vendors: vec![Vendor::Claude, Vendor::Codex],
        current_round: 1,
        max_rounds: 3,
        user_message_excerpt: "u".to_string(),
        batch_messages: vec![],
        recent_messages: vec![],
        blocked_vendors: vec![],
    };
    let ho_raw = "Note: if (ok) {\n{\"decision\":\"handoff\",\"next_vendor\":\"codex\",\"focus_note\":\"run tests\",\"reason\":\"verify\"}\nTrailing: {\"note\":\"done\"}";
    let ho_dec = parse_handoff_decision(ho_raw, &ho_snap).unwrap();
    assert_eq!(ho_dec.decision, HandoffAction::Handoff);
    assert_eq!(ho_dec.next_vendor, Some(Vendor::Codex));
}

#[test]
fn entry_explicit_targets_hard_constraint_and_handoff_blocked_target_and_unlimited_rounds() {
    // 1. Entry prompt instructs preserving explicit targets.
    let snap_single_explicit = EntrySnapshot {
        room_id: "rm_ex".to_string(),
        room_title: "Explicit".to_string(),
        has_repo: true,
        is_git_repo: true,
        edit_mode: RoomEditMode::Isolated,
        auto_chat_enabled: false,
        enabled_vendors: vec![Vendor::Claude, Vendor::Codex],
        user_message: "@Codex fix this bug".to_string(),
        explicit_targets: vec![Vendor::Codex, Vendor::Agy], // Agy disabled -> filtered to [Codex]
        inflight_turns: vec![InflightTurnSummary {
            vendor: Vendor::Codex,
            msg_id: 7,
            mode: RoomTurnMode::Readonly,
            elapsed_sec: 10,
            prompt_excerpt: "old".to_string(),
            recent_steps: vec![],
            partial_output: String::new(),
        }],
        recent_messages: vec![],
        active_skill_hint: None,
    };
    let (sys_e, _) = build_entry_prompt(&snap_single_explicit);
    assert!(
        sys_e.contains("Explicit @mentions/targets") && sys_e.contains("MUST preserve"),
        "entry prompt must instruct preserving explicit_targets: {sys_e}"
    );

    // LLM attempts to substitute Claude and `keep_and_skip` Codex -> parser enforces Codex
    // and upgrades `keep_and_skip` -> `keep_and_queue`.
    let dec = parse_entry_decision(
        r#"{"action":"single","targets":["claude"],"allow_write":true,"inflight_actions":{"codex":"keep_and_skip"},"reason":"reroute"}"#,
        &snap_single_explicit,
    )
    .unwrap();
    assert_eq!(dec.targets, vec![Vendor::Codex]);
    assert_eq!(
        dec.inflight_actions.get(&Vendor::Codex),
        Some(&InflightAction::KeepAndQueue)
    );

    // 2. Multiple explicit targets while LLM returns `single` -> preserves ALL explicit targets
    //    and upgrades `single` to `Discuss` (readonly) or `SequentialDev` (allow_write).
    let mut snap_multi_explicit = snap_single_explicit.clone();
    snap_multi_explicit.explicit_targets = vec![Vendor::Claude, Vendor::Codex];
    let dec_ro = parse_entry_decision(
        r#"{"action":"single","targets":["claude"],"allow_write":false,"reason":"compare"}"#,
        &snap_multi_explicit,
    )
    .unwrap();
    assert_eq!(dec_ro.targets, vec![Vendor::Claude, Vendor::Codex]);
    assert_eq!(dec_ro.action, EntryAction::Discuss);
    assert!(!dec_ro.allows_write());

    let dec_rw = parse_entry_decision(
        r#"{"action":"single","targets":["claude"],"allow_write":true,"reason":"implement"}"#,
        &snap_multi_explicit,
    )
    .unwrap();
    assert_eq!(dec_rw.targets, vec![Vendor::Claude, Vendor::Codex]);
    assert_eq!(dec_rw.action, EntryAction::SequentialDev);
    assert!(dec_rw.allows_write());

    // 3. HandoffDecision.blocked_target distinguishes blocked target vs disabled/done, and
    //    `build_handoff_prompt` formats `max_rounds == 0` as `unlimited` (never `round X/0`).
    let ho_unlim = HandoffSnapshot {
        room_id: "rm_u".to_string(),
        has_repo: true,
        collab_mode: RoomCollabMode::Auto,
        current_mode: RoomTurnMode::Write,
        user_requested_readonly: false,
        enabled_vendors: vec![Vendor::Claude, Vendor::Codex],
        current_round: 2,
        max_rounds: 0,
        user_message_excerpt: "keep going".to_string(),
        batch_messages: vec![],
        recent_messages: vec![],
        blocked_vendors: vec![Vendor::Claude],
    };
    let (_, usr_h) = build_handoff_prompt(&ho_unlim);
    assert!(
        usr_h.contains("round 2 (unlimited)"),
        "expected unlimited round format, got:\n{usr_h}"
    );
    assert!(!usr_h.contains("round 2/0"), "must never emit round 2/0");

    // Blocked enabled vendor -> Done + blocked_target = Some(Claude).
    let blocked = parse_handoff_decision(
        r#"{"decision":"handoff","next_vendor":"claude","reason":"need claude"}"#,
        &ho_unlim,
    )
    .unwrap();
    assert_eq!(blocked.decision, HandoffAction::Done);
    assert_eq!(blocked.next_vendor, None);
    assert_eq!(blocked.blocked_target, Some(Vendor::Claude));

    // Disabled vendor -> Done + blocked_target = None.
    let disabled = parse_handoff_decision(
        r#"{"decision":"handoff","next_vendor":"agy","reason":"try disabled"}"#,
        &ho_unlim,
    )
    .unwrap();
    assert_eq!(disabled.decision, HandoffAction::Done);
    assert_eq!(disabled.next_vendor, None);
    assert_eq!(disabled.blocked_target, None);

    // Explicit Done/AskUser while Claude is blocked -> blocked_target = None (no false quota pause).
    let legit_done = parse_handoff_decision(
        r#"{"decision":"done","reason":"already answered"}"#,
        &ho_unlim,
    )
    .unwrap();
    assert_eq!(legit_done.decision, HandoffAction::Done);
    assert_eq!(legit_done.blocked_target, None);
}

// ---------------------------------------------------------------------------
// 9. Post-v0.1.4 Live-Run Fixes: Issue A (!has_repo + Clamp Notes),
//    Issue B (Autonomous Discuss -> Write Dev & Guardrails),
//    Live Bugs #48 #2 & #48 #8 (Head+Tail Excerpts, Nuanced Anti-Rework, Same-Language)
// ---------------------------------------------------------------------------

#[test]
fn issue_a_user_readonly_detection_and_entry_policy_clamp_notes() {
    // 1. Zh / En unambiguous read-only phrase detection.
    for ro in [
        "这次只讨论方案，先别写",
        "仅讨论接口设计",
        "请只分析日志原因",
        "仅分析性能瓶颈",
        "只给方案就行",
        "不要改代码，看看问题",
        "别改代码！",
        "先别改，先说清楚",
        "不要修改文件",
        "不要改文件",
        "别动代码",
        "保持只读模式",
        "Let's only discuss the architecture first.",
        "Discuss only, thanks!",
        "Please just discuss trade-offs",
        "DO NOT EDIT any files",
        "Don't edit src/main.rs",
        "Please don\u{2019}t modify anything yet",
        "Do not modify the repo",
        "No code changes for now",
        "Make no file edits!",
        "Keep this read-only only",
    ] {
        assert!(
            user_request_forbids_write(ro),
            "expected read-only phrase to trigger guard: {ro}"
        );
    }

    for writable in [
        "",
        "开始吧，按讨论好的方案写代码",
        "确认范围，开始实现魔刀千刃",
        "Discuss briefly then implement the fix",
        "Please do not editorialize in the commit message; implement login",
        "修复这个 bug 并跑测试",
    ] {
        assert!(
            !user_request_forbids_write(writable),
            "false positive read-only match on: {writable}"
        );
    }

    // 2. Entry parser clamps explicit user read-only prompts and appends concise clamp note
    //    (even when LLM emitted a very long reason, keeping total <= 300 chars).
    let long_llm_reason = "并行开发可以拆分 Java 和资源目录，互不冲突。".repeat(14);
    let zh_ro_snap = EntrySnapshot {
        room_id: "rm_ro".to_string(),
        room_title: "魔刀千刃".to_string(),
        has_repo: false,
        is_git_repo: false,
        edit_mode: RoomEditMode::Isolated,
        auto_chat_enabled: false,
        enabled_vendors: vec![Vendor::Claude, Vendor::Agy],
        user_message: "先只讨论一下架构，不要改代码".to_string(),
        explicit_targets: vec![],
        inflight_turns: vec![],
        recent_messages: vec![],
        active_skill_hint: None,
    };
    let raw_parallel = serde_json::json!({
        "action": "parallel_dev",
        "targets": ["claude", "agy"],
        "reason": long_llm_reason,
    })
    .to_string();
    let clamped = parse_entry_decision(&raw_parallel, &zh_ro_snap).unwrap();
    assert_eq!(clamped.action, EntryAction::Discuss);
    assert!(!clamped.allows_write());
    assert!(
        clamped.reason.contains("规则限制") && clamped.reason.contains("只读"),
        "expected Zh clamp note in reason, got: {}",
        clamped.reason
    );
    assert!(
        clamped.reason.chars().count() <= 300,
        "clamped reason exceeded 300 chars: {}",
        clamped.reason.chars().count()
    );

    // 3. Single(allow_write=true) + English read-only request -> clamps allow_write=false + note.
    let en_ro_snap = EntrySnapshot {
        room_id: "rm_ro_en".to_string(),
        room_title: "Arch".to_string(),
        has_repo: false,
        is_git_repo: false,
        edit_mode: RoomEditMode::Direct,
        auto_chat_enabled: false,
        enabled_vendors: vec![Vendor::Claude, Vendor::Codex],
        user_message: "Please don't edit files, only discuss".to_string(),
        explicit_targets: vec![],
        inflight_turns: vec![],
        recent_messages: vec![],
        active_skill_hint: None,
    };
    let clamped_single = parse_entry_decision(
        r#"{"action":"single","targets":["claude"],"allow_write":true,"reason":"Claude can patch it"}"#,
        &en_ro_snap,
    )
    .unwrap();
    assert_eq!(clamped_single.action, EntryAction::Single);
    assert!(!clamped_single.allows_write());
    assert!(
        clamped_single.reason.contains("policy clamp"),
        "expected En clamp note in reason, got: {}",
        clamped_single.reason
    );

    // 4. Entry prompt no longer claims `has_repo=true` is required for writes and explains
    //    default workspace + non-overlapping focus_notes guidance.
    let (sys_e, _) = build_entry_prompt(&zh_ro_snap);
    assert!(
        !sys_e.contains("requires has_repo=true"),
        "build_entry_prompt must not require has_repo=true:\n{sys_e}"
    );
    assert!(
        !sys_e.contains("and has_repo=true"),
        "build_entry_prompt must not require has_repo=true for single write:\n{sys_e}"
    );
    assert!(sys_e.contains("default workspace"));
    assert!(sys_e.contains("non-overlapping file ownership"));
    assert!(sys_e.contains("same language as user_message"));
}

#[test]
fn issue_b_handoff_autonomous_write_upgrade_and_hard_guardrails() {
    // Serde & as_str coverage for new HandoffAction variants.
    assert_eq!(
        HandoffAction::StartParallelDev.as_str(),
        "start_parallel_dev"
    );
    assert_eq!(
        HandoffAction::StartSequentialDev.as_str(),
        "start_sequential_dev"
    );
    assert_eq!(
        serde_json::to_string(&HandoffAction::StartParallelDev).unwrap(),
        "\"start_parallel_dev\""
    );
    assert_eq!(
        serde_json::to_string(&HandoffAction::StartSequentialDev).unwrap(),
        "\"start_sequential_dev\""
    );

    let base_snap = HandoffSnapshot {
        room_id: "rm_dev".to_string(),
        has_repo: false, // Issue A + B together: no bound repo still allows write dev!
        collab_mode: RoomCollabMode::Auto,
        current_mode: RoomTurnMode::Readonly,
        user_requested_readonly: false,
        enabled_vendors: vec![Vendor::Claude, Vendor::Agy],
        current_round: 1,
        max_rounds: 0,
        user_message_excerpt: "确认方案后直接开始实现魔刀千刃".to_string(),
        batch_messages: vec![RecentMessageSummary {
            msg_id: 41,
            sender: "claude".to_string(),
            mode: RoomTurnMode::Readonly,
            status: RoomMessageStatus::Done,
            content_excerpt: "已对齐契约，可以开始分工写代码".to_string(),
            mentions: vec![],
            has_choice_block: false,
            changed_files: vec![],
        }],
        recent_messages: vec![],
        blocked_vendors: vec![],
    };

    // 1. Happy path: Discuss -> StartParallelDev with focus_notes (strips disabled Codex).
    let par = parse_handoff_decision(
        r#"{
            "decision": "start_parallel_dev",
            "next_vendors": ["claude", "codex", "agy", "claude"],
            "focus_notes": {
                "claude": "负责 Java 代码与 Gradle 构建",
                "agy": "负责贴图与音效资源，不碰 Java 文件",
                "codex": "disabled vendor ignored"
            },
            "reason": "契约已对齐，转入并行开发"
        }"#,
        &base_snap,
    )
    .unwrap();
    assert_eq!(par.decision, HandoffAction::StartParallelDev);
    assert_eq!(par.next_vendor, None);
    assert_eq!(par.next_vendors, vec![Vendor::Claude, Vendor::Agy]);
    assert!(par.allow_write);
    assert_eq!(par.blocked_target, None);
    assert_eq!(par.focus_notes.len(), 2);
    assert_eq!(
        par.focus_notes.get(&Vendor::Claude).map(String::as_str),
        Some("负责 Java 代码与 Gradle 构建")
    );
    assert_eq!(
        par.focus_notes.get(&Vendor::Agy).map(String::as_str),
        Some("负责贴图与音效资源，不碰 Java 文件")
    );

    // 2. Happy path: StartSequentialDev via synonym + `"targets"` fallback key.
    let seq = parse_handoff_decision(
        r#"{
            "decision": "sequential_dev",
            "targets": ["agy", "claude"],
            "focus_note": "先补齐资源再编译验证",
            "reason": "存在共享文件依赖，改为顺序接力开发"
        }"#,
        &base_snap,
    )
    .unwrap();
    assert_eq!(seq.decision, HandoffAction::StartSequentialDev);
    assert_eq!(seq.next_vendor, None);
    assert_eq!(seq.next_vendors, vec![Vendor::Agy, Vendor::Claude]);
    assert!(seq.allow_write);
    assert_eq!(seq.focus_note, "先补齐资源再编译验证");
    assert!(seq.focus_notes.is_empty());

    // 3. Happy path: single-vendor Handoff with allow_write=true upgrades Readonly -> Write.
    let single_upgrade = parse_handoff_decision(
        r#"{
            "decision": "handoff",
            "next_vendor": "claude",
            "allow_write": true,
            "focus_note": "直接修改 ModaoRenderer.java 并构建",
            "reason": "单成员收尾更快"
        }"#,
        &base_snap,
    )
    .unwrap();
    assert_eq!(single_upgrade.decision, HandoffAction::Handoff);
    assert_eq!(single_upgrade.next_vendor, Some(Vendor::Claude));
    assert!(single_upgrade.next_vendors.is_empty());
    assert!(single_upgrade.allow_write);

    // 4. Existing Write relay with omitted allow_write still parses cleanly as Handoff
    //    (orchestrator preserves monotonic Write mode).
    let mut write_snap = base_snap.clone();
    write_snap.current_mode = RoomTurnMode::Write;
    let write_relay = parse_handoff_decision(
        r#"{"decision":"handoff","next_vendor":"claude","focus_note":"重新构建 jar","reason":"Agy 补齐音效后交回构建"}"#,
        &write_snap,
    )
    .unwrap();
    assert_eq!(write_relay.decision, HandoffAction::Handoff);
    assert_eq!(write_relay.next_vendor, Some(Vendor::Claude));
    assert!(!write_relay.allow_write);

    // 5. Hard Guardrail 1: Choice card in batch blocks StartParallelDev / StartSequentialDev /
    //    writable Handoff -> forces AskUser with allow_write=false and annotated reason.
    let mut choice_snap = base_snap.clone();
    choice_snap.batch_messages[0].has_choice_block = true;
    for raw_choice in [
        r#"{"decision":"start_parallel_dev","next_vendors":["claude","agy"],"reason":"start coding"}"#,
        r#"{"decision":"start_sequential_dev","next_vendors":["claude","agy"],"reason":"start relay"}"#,
        r#"{"decision":"handoff","next_vendor":"claude","allow_write":true,"reason":"start single"}"#,
    ] {
        let dec = parse_handoff_decision(raw_choice, &choice_snap).unwrap();
        assert_eq!(dec.decision, HandoffAction::AskUser);
        assert_eq!(dec.next_vendor, None);
        assert!(dec.next_vendors.is_empty());
        assert!(!dec.allow_write);
        assert!(dec.focus_notes.is_empty());
        assert!(
            dec.reason.contains("选项卡") || dec.reason.contains("choice card"),
            "expected choice-card clamp note in reason, got: {}",
            dec.reason
        );
    }

    // 6. Hard Guardrail 2: user_requested_readonly flag or read-only user prompt downgrades
    //    batch dev -> Done and strips allow_write=false on single Handoff.
    let mut ro_flag_snap = base_snap.clone();
    ro_flag_snap.user_requested_readonly = true;
    let ro_par = parse_handoff_decision(
        r#"{"decision":"start_parallel_dev","next_vendors":["claude","agy"],"reason":"准备开始写代码"}"#,
        &ro_flag_snap,
    )
    .unwrap();
    assert_eq!(ro_par.decision, HandoffAction::Done);
    assert!(!ro_par.allow_write);
    assert!(ro_par.next_vendors.is_empty());
    assert!(
        ro_par.reason.contains("只读"),
        "expected readonly clamp note, got: {}",
        ro_par.reason
    );

    let ro_handoff = parse_handoff_decision(
        r#"{"decision":"handoff","next_vendor":"agy","allow_write":true,"focus_note":"补充设计","reason":"需要对齐细节"}"#,
        &ro_flag_snap,
    )
    .unwrap();
    assert_eq!(ro_handoff.decision, HandoffAction::Handoff);
    assert_eq!(ro_handoff.next_vendor, Some(Vendor::Agy));
    assert!(!ro_handoff.allow_write);
    assert!(
        ro_handoff.reason.contains("只读"),
        "expected readonly strip clamp note, got: {}",
        ro_handoff.reason
    );

    let mut ro_text_snap = base_snap.clone();
    ro_text_snap.user_message_excerpt = "Only discuss the design, do not edit files.".to_string();
    let ro_seq = parse_handoff_decision(
        r#"{"decision":"start_sequential_dev","next_vendors":["claude","agy"],"reason":"implement"}"#,
        &ro_text_snap,
    )
    .unwrap();
    assert_eq!(ro_seq.decision, HandoffAction::Done);
    assert!(!ro_seq.allow_write);
    assert!(ro_seq.next_vendors.is_empty());
    assert!(ro_seq.reason.contains("policy clamp"));

    // 7. Hard Guardrail 3: ANY enabled requested vendor in blocked_vendors triggers
    //    blocked_target = Some(first_blocked) + Done + empty next_vendors (no partial dispatch!).
    let mut blocked_snap = base_snap.clone();
    blocked_snap.blocked_vendors = vec![Vendor::Claude];
    let blocked_batch = parse_handoff_decision(
        r#"{"decision":"start_parallel_dev","next_vendors":["agy","claude"],"focus_notes":{"agy":"assets","claude":"java"},"reason":"parallel dev"}"#,
        &blocked_snap,
    )
    .unwrap();
    assert_eq!(blocked_batch.decision, HandoffAction::Done);
    assert_eq!(blocked_batch.blocked_target, Some(Vendor::Claude));
    assert!(blocked_batch.next_vendors.is_empty());
    assert!(!blocked_batch.allow_write);
    assert!(blocked_batch.focus_notes.is_empty());
    assert!(
        blocked_batch.reason.contains("配额") || blocked_batch.reason.contains("quota"),
        "expected blocked clamp note, got: {}",
        blocked_batch.reason
    );

    // Disabled-only target while Claude is blocked -> Done with blocked_target == None.
    let disabled_batch = parse_handoff_decision(
        r#"{"decision":"start_parallel_dev","next_vendors":["codex"],"reason":"codex only"}"#,
        &blocked_snap,
    )
    .unwrap();
    assert_eq!(disabled_batch.decision, HandoffAction::Done);
    assert_eq!(disabled_batch.blocked_target, None);
    assert!(disabled_batch.next_vendors.is_empty());

    // Blocked target on writable Handoff when user_requested_readonly=true must NOT emit
    // contradictory "kept handoff read-only" text alongside stopping.
    let mut ro_blocked_snap = blocked_snap.clone();
    ro_blocked_snap.user_requested_readonly = true;
    let ro_blocked = parse_handoff_decision(
        r#"{"decision":"handoff","next_vendor":"claude","allow_write":true,"reason":"need claude"}"#,
        &ro_blocked_snap,
    )
    .unwrap();
    assert_eq!(ro_blocked.decision, HandoffAction::Done);
    assert_eq!(ro_blocked.blocked_target, Some(Vendor::Claude));
    assert!(!ro_blocked.reason.contains("保持只读交接"));
}

#[test]
fn live_bugs_48_2_and_48_8_prompts_preserve_head_tail_nuanced_rework_and_same_language() {
    // 1. Stop-loss prompt requires same-language reason and preserves head + tail of long excerpts.
    let head_mark = "HEAD_SUMMARY_MARKER_ALPHA";
    let tail_mark = "TAIL_CHOICES_MARKER_OMEGA_parley-choices";
    let long_body = format!("{head_mark} {} {tail_mark}", "中间详细实现说明".repeat(220));
    let sl_snap = StopLossSnapshot {
        room_id: "rm_sl".to_string(),
        trigger_vendor: Vendor::Claude,
        trigger_msg_id: 37,
        trigger_has_choice_block: true,
        trigger_content_excerpt: long_body.clone(),
        inflight_siblings: vec![],
        user_message_excerpt: "请实现魔刀千刃".to_string(),
    };
    let (sys_s, usr_s) = build_stop_loss_prompt(&sl_snap);
    assert!(
        sys_s.contains("same language as user_message"),
        "stop-loss prompt missing same-language rule:\n{sys_s}"
    );
    assert!(usr_s.contains(head_mark), "stop-loss prompt lost head excerpt");
    assert!(
        usr_s.contains(tail_mark),
        "stop-loss prompt lost tail excerpt (choice block / mentions)"
    );

    // 2. Handoff prompt requires same-language reason, exposes current_mode & user_requested_readonly,
    //    documents autonomous write upgrades, has nuanced mutual-mention rule, and preserves
    //    head + tail of 1000-char & raw long batch messages without re-chopping at 260 chars.
    let pre_truncated_1000 = format!(
        "{head_mark} {} \n…\n {} {tail_mark}",
        "前文方案".repeat(80),
        "尾部落盘问题 @claude @agy ".repeat(18)
    );
    assert!(pre_truncated_1000.chars().count() <= 1050);

    let ho_snap = HandoffSnapshot {
        room_id: "rm_ho".to_string(),
        has_repo: false,
        collab_mode: RoomCollabMode::Auto,
        current_mode: RoomTurnMode::Readonly,
        user_requested_readonly: true,
        enabled_vendors: vec![Vendor::Claude, Vendor::Agy],
        current_round: 1,
        max_rounds: 0,
        user_message_excerpt: "只讨论方案，不要改代码".to_string(),
        batch_messages: vec![
            RecentMessageSummary {
                msg_id: 41,
                sender: "claude".to_string(),
                mode: RoomTurnMode::Readonly,
                status: RoomMessageStatus::Done,
                content_excerpt: pre_truncated_1000,
                mentions: vec![Vendor::Agy],
                has_choice_block: false,
                changed_files: vec![],
            },
            RecentMessageSummary {
                msg_id: 42,
                sender: "agy".to_string(),
                mode: RoomTurnMode::Readonly,
                status: RoomMessageStatus::Done,
                content_excerpt: long_body,
                mentions: vec![Vendor::Claude],
                has_choice_block: false,
                changed_files: vec![],
            },
        ],
        recent_messages: vec![],
        blocked_vendors: vec![],
    };

    let (sys_h, usr_h) = build_handoff_prompt(&ho_snap);
    assert!(
        sys_h.contains("same language as user_message"),
        "handoff prompt missing same-language rule:\n{sys_h}"
    );
    assert!(sys_h.contains("start_parallel_dev"));
    assert!(sys_h.contains("start_sequential_dev"));
    assert!(sys_h.contains("allow_write"));
    assert!(sys_h.contains("focus_notes"));
    assert!(
        !sys_h.contains("If siblings mutually @mentioned each other or one sibling already answered/resolved what another asked, return `done`!"),
        "old blunt mutual-mention rule must be replaced:\n{sys_h}"
    );
    assert!(
        sys_h.contains("conflicting contracts") && sys_h.contains("thank-yous"),
        "nuanced mutual-mention rule missing from handoff prompt:\n{sys_h}"
    );
    assert!(usr_h.contains("current_mode=readonly"));
    assert!(usr_h.contains("user_requested_readonly=true"));
    // Both #41 (<=1050 chars) and #42 (raw >1800 chars) must keep head AND tail markers!
    assert_eq!(
        usr_h.matches(head_mark).count(),
        2,
        "expected both batch messages to preserve head markers"
    );
    assert_eq!(
        usr_h.matches(tail_mark).count(),
        2,
        "expected both batch messages to preserve tail markers (not re-chopped to 260 chars)"
    );
}

/// A 1534-character reply once lost the heading "先不按类别拆工具" to a 400 + 600 character excerpt; the
/// arbiter saw only its reasoning and told the member it wanted the opposite.
#[test]
fn handoff_prompt_shows_whole_replies_and_says_where_text_is_missing() {
    let reply = |msg_id: i64, sender: &str, text: String| RecentMessageSummary {
        msg_id,
        sender: sender.to_string(),
        mode: RoomTurnMode::Readonly,
        status: RoomMessageStatus::Done,
        content_excerpt: text,
        mentions: vec![],
        has_choice_block: false,
        changed_files: vec![],
    };
    let view = "3. **先不按类别拆工具**：决策选错类别，工具代理就没工具可用。";
    let claude = format!("{}{view}\n{}", "前面的说明文字。\n".repeat(100), "后面的实现细节。\n".repeat(70));
    let agy = format!("开头主张\n{}结尾提问 @Claude", "很长的方案正文。\n".repeat(2_000));
    let snap = HandoffSnapshot {
        room_id: "rm_v".to_string(),
        has_repo: false,
        collab_mode: RoomCollabMode::Auto,
        current_mode: RoomTurnMode::Readonly,
        user_requested_readonly: false,
        enabled_vendors: vec![Vendor::Claude, Vendor::Agy],
        current_round: 1,
        max_rounds: 0,
        user_message_excerpt: "你们讨论一下要怎么改架构".to_string(),
        batch_messages: vec![reply(121, "claude", claude.clone()), reply(122, "agy", agy)],
        recent_messages: vec![reply(119, "user", "更早的消息".into()), reply(121, "claude", "重复的摘录".into())],
        blocked_vendors: vec![],
    };
    for limit in [HANDOFF_PROMPT_BYTES, HANDOFF_PROMPT_BYTES_CLAUDE_CLI] {
        let (sys, usr) = build_handoff_prompt_within(&snap, limit);
        assert!(usr.len() <= limit, "{} > {limit}", usr.len());
        assert!(usr.contains(claude.trim()), "the shorter reply has to be there in full");
        assert!(usr.contains("开头主张") && usr.contains("结尾提问 @Claude"));
        assert!(usr.contains("characters left out"), "the cut in the long reply has to be marked");
        assert!(usr.contains("更早的消息") && !usr.contains("重复的摘录"));
        assert!(sys.contains("never guess text marked"));
    }
}

// ---------------------------------------------------------------------------
// 10. Deep Audit Polish Regression Tests (#68 #1–#9 & #70 #1)
// ---------------------------------------------------------------------------

#[test]
fn audit_68_1_user_request_forbids_write_eliminates_false_positives_while_keeping_true_positives() {
    // False-positive regressions: MUST return `false`.
    for writable in [
        // Negated read-only (ZH & EN)
        "不要只讨论，直接写代码",
        "别再只给方案了，开始改",
        "别只分析，直接改",
        "不要再只讨论了，开始实现吧",
        "不要一直只分析，动手修掉",
        "Don't just discuss, implement it",
        "Don't only discuss—write the code",
        "Do not only discuss, start coding",
        "Let's not just discuss this, let's build it",
        "We shouldn't just discuss; let's implement",
        // Idiomatic `不仅/不只` ("not only X, also implement")
        "不仅讨论方案，直接实现",
        "不仅分析问题，顺手修掉",
        "不只讨论，还要写代码",
        "不只给方案，直接改代码",
        "不仅只讨论，还要补测试",
        // Historical / meta-mentions / repair / bare `只读模式`
        "之前卡在只读模式了，现在直接改代码",
        "修复只读模式判断 bug",
        "刚才说先别改，现在可以改了",
        "之前说不要改代码，现在开始改吧",
        "退出只读模式，直接写代码",
        "解除只读模式",
        "不要用只读模式，直接改代码",
        "别保持只读模式，可以写代码了",
        "为什么进入只读模式了？",
        "只读模式",
        "Earlier I said do not edit, now implement it",
        "Fix the read-only only check in arbiter.rs",
        "Fix the do not edit false positive",
        // Quoted & backtick spans
        "修复 `user_request_forbids_write` 里对 `只讨论` 和 `do not edit` 的误判",
        "把日志里 \"不要改代码\" 的判断修一下",
        "修复「只读模式」提示文案",
        "修复“先别改”误判问题",
        "Fix 'don't edit' detection bug in arbiter.rs",
        "```rust\n// do not edit\n```\n实现登录功能",
        // Scoped negative constraints paired with positive edit requests
        "Do not edit config.rs, fix arbiter.rs instead",
        "Don't modify existing tests, refactor the parser",
        "Do not edit `config.rs`, fix `arbiter.rs` instead",
        "Do not edit config.rs but fix arbiter.rs",
        "Do not edit config.rs and fix arbiter.rs",
        "Fix arbiter.rs, don't edit config.rs",
        "不要改文件头注释，改下面逻辑",
        "改下面逻辑，不要改文件头注释",
        "不要修改文件 config.rs，改 arbiter.rs",
        "不要改代码风格，直接修 bug",
        "先别改 config.rs，先改 arbiter.rs",
    ] {
        assert!(
            !user_request_forbids_write(writable),
            "false positive read-only match on: {writable}"
        );
    }

    // Subtle true positives: MUST still return `true`.
    for readonly in [
        "保持只读模式",
        "请用只读模式分析一下",
        "进入只读模式",
        "只读模式即可",
        "在只读模式下讨论设计",
        "不要改文件头注释，先讨论一下修复方案",
        "Don't edit config.rs, only discuss the fix",
        "Don't edit src/main.rs",
        "Don't edit config.rs and tests.rs",
        "Don't edit any files, fix arbiter.rs instead",
        "不要只讨论架构，先别改代码",
        "之前只讨论了，这次还是只讨论",
        "别写代码只讨论",
        "测试一下不要改代码",
        "排查一下只分析原因",
        "先别改代码",
        "先别改，先说清楚",
    ] {
        assert!(
            user_request_forbids_write(readonly),
            "missed genuine read-only request: {readonly}"
        );
    }
}

#[test]
fn audit_68_2_3_5_6_handoff_write_guard_blocked_intent_choice_guard_and_single_norm() {
    let base_ro = HandoffSnapshot {
        room_id: "rm_audit".to_string(),
        has_repo: true,
        collab_mode: RoomCollabMode::Auto,
        current_mode: RoomTurnMode::Readonly,
        user_requested_readonly: false,
        enabled_vendors: vec![Vendor::Claude, Vendor::Agy],
        current_round: 1,
        max_rounds: 3,
        user_message_excerpt: "实现功能".to_string(),
        batch_messages: vec![RecentMessageSummary {
            msg_id: 10,
            sender: "claude".to_string(),
            mode: RoomTurnMode::Readonly,
            status: RoomMessageStatus::Done,
            content_excerpt: "方案已对齐".to_string(),
            mentions: vec![],
            has_choice_block: false,
            changed_files: vec![],
        }],
        recent_messages: vec![],
        blocked_vendors: vec![],
    };

    // #68 #2: `build_handoff_prompt` explicitly forbids start_parallel_dev / start_sequential_dev
    // when current_mode=write and stays well under Codex's 3900-byte budget.
    let (sys_h, _) = build_handoff_prompt(&base_ro);
    assert!(
        sys_h.contains("current_mode=write") && sys_h.contains("NEVER emit `start_parallel_dev`"),
        "handoff prompt must forbid batch dev in write mode:\n{sys_h}"
    );
    assert!(
        sys_h.len() < 3900,
        "handoff system prompt exceeded 3900 bytes: {}",
        sys_h.len()
    );

    // #68 #2: When current_mode == Write, multi-vendor StartParallelDev / StartSequentialDev
    // clamps cleanly to Done with a clamp note (and does NOT falsely set blocked_target).
    let mut write_snap = base_ro.clone();
    write_snap.current_mode = RoomTurnMode::Write;
    write_snap.blocked_vendors = vec![Vendor::Claude];
    for raw in [
        r#"{"decision":"start_parallel_dev","next_vendors":["claude","agy"],"reason":"继续并行开发"}"#,
        r#"{"decision":"start_sequential_dev","next_vendors":["claude","agy"],"reason":"继续顺序开发"}"#,
    ] {
        let dec = parse_handoff_decision(raw, &write_snap).unwrap();
        assert_eq!(dec.decision, HandoffAction::Done);
        assert!(dec.next_vendors.is_empty());
        assert_eq!(dec.next_vendor, None);
        assert!(!dec.allow_write);
        assert_eq!(dec.blocked_target, None);
        assert!(!dec.blocked_write_intent);
        assert!(
            dec.reason.contains("规则限制") && dec.reason.contains("可写"),
            "expected write-mode clamp note, got: {}",
            dec.reason
        );
    }

    // #68 #2: In current_mode == Write, single-vendor StartParallelDev clamps to single-vendor
    // writable Handoff (promoting focus_notes[v] into focus_note) when non-blocked.
    let write_single = parse_handoff_decision(
        r#"{"decision":"start_parallel_dev","next_vendors":["agy"],"focus_notes":{"agy":"修复音效资源"},"reason":"只需 Agy 收尾"}"#,
        &write_snap,
    )
    .unwrap();
    assert_eq!(write_single.decision, HandoffAction::Handoff);
    assert_eq!(write_single.next_vendor, Some(Vendor::Agy));
    assert!(write_single.next_vendors.is_empty());
    assert!(write_single.allow_write);
    assert_eq!(write_single.focus_note, "修复音效资源");
    assert!(write_single.focus_notes.is_empty());
    assert!(write_single.reason.contains("单成员交接"));

    // #68 #6: In current_mode == Readonly, single-vendor StartParallelDev / StartSequentialDev
    // (including duplicates or disabled sibling) normalizes to single-vendor writable Handoff.
    for raw in [
        r#"{"decision":"start_parallel_dev","next_vendors":["claude"],"focus_notes":{"claude":"实现核心类"},"reason":"单成员开发"}"#,
        r#"{"decision":"start_parallel_dev","next_vendors":["claude","codex"],"focus_notes":{"claude":"实现核心类"},"reason":"单成员开发"}"#,
        r#"{"decision":"start_sequential_dev","next_vendors":["claude","claude"],"focus_notes":{"claude":"实现核心类"},"reason":"单成员开发"}"#,
    ] {
        let dec = parse_handoff_decision(raw, &base_ro).unwrap();
        assert_eq!(dec.decision, HandoffAction::Handoff);
        assert_eq!(dec.next_vendor, Some(Vendor::Claude));
        assert!(dec.next_vendors.is_empty());
        assert!(dec.allow_write);
        assert_eq!(dec.focus_note, "实现核心类");
        assert!(dec.focus_notes.is_empty());
    }

    // #68 #3 & #70 #1: Blocked write-upgrade sets `blocked_write_intent = true` while keeping
    // `allow_write = false` on downgraded `Done`, populates `blocked_targets`, and prefers
    // `Vendor::Claude` for `blocked_target` when multiple targets are blocked.
    let mut multi_blocked = base_ro.clone();
    multi_blocked.blocked_vendors = vec![Vendor::Agy, Vendor::Claude];
    let blk_par = parse_handoff_decision(
        r#"{"decision":"start_parallel_dev","next_vendors":["agy","claude"],"reason":"并行开发"}"#,
        &multi_blocked,
    )
    .unwrap();
    assert_eq!(blk_par.decision, HandoffAction::Done);
    assert!(!blk_par.allow_write);
    assert_eq!(blk_par.blocked_target, Some(Vendor::Claude));
    assert_eq!(blk_par.blocked_targets, vec![Vendor::Agy, Vendor::Claude]);
    assert!(blk_par.blocked_write_intent);

    // Writable single Handoff targeting blocked Claude -> blocked_write_intent = true, allow_write = false.
    let blk_ho_write = parse_handoff_decision(
        r#"{"decision":"handoff","next_vendor":"claude","allow_write":true,"reason":"交由 Claude 编码"}"#,
        &multi_blocked,
    )
    .unwrap();
    assert_eq!(blk_ho_write.decision, HandoffAction::Done);
    assert!(!blk_ho_write.allow_write);
    assert_eq!(blk_ho_write.blocked_target, Some(Vendor::Claude));
    assert_eq!(blk_ho_write.blocked_targets, vec![Vendor::Claude]);
    assert!(blk_ho_write.blocked_write_intent);
    let ser_blk = serde_json::to_string(&blk_ho_write).unwrap();
    assert!(ser_blk.contains("\"blocked_write_intent\":true"));
    assert!(ser_blk.contains("\"blocked_targets\":[\"claude\"]"));

    // Read-only single Handoff targeting blocked Claude -> blocked_write_intent = false.
    let blk_ho_ro = parse_handoff_decision(
        r#"{"decision":"handoff","next_vendor":"claude","allow_write":false,"reason":"请 Claude 评审"}"#,
        &multi_blocked,
    )
    .unwrap();
    assert_eq!(blk_ho_ro.decision, HandoffAction::Done);
    assert!(!blk_ho_ro.allow_write);
    assert_eq!(blk_ho_ro.blocked_target, Some(Vendor::Claude));
    assert!(!blk_ho_ro.blocked_write_intent);
    let ser_ro = serde_json::to_string(&blk_ho_ro).unwrap();
    assert!(!ser_ro.contains("blocked_write_intent"));

    // Read-only user request strips write intent before blocked check -> blocked_write_intent = false.
    let mut ro_blocked = multi_blocked.clone();
    ro_blocked.user_requested_readonly = true;
    let blk_ro_clamped = parse_handoff_decision(
        r#"{"decision":"handoff","next_vendor":"claude","allow_write":true,"reason":"请 Claude 编码"}"#,
        &ro_blocked,
    )
    .unwrap();
    assert_eq!(blk_ro_clamped.decision, HandoffAction::Done);
    assert_eq!(blk_ro_clamped.blocked_target, Some(Vendor::Claude));
    assert!(!blk_ro_clamped.blocked_write_intent);

    // A choice card blocks edits, not talk: a handoff without `allow_write` passes read-only in
    // both modes, and a card left earlier in the round still holds back a dev batch.
    for mode in [RoomTurnMode::Write, RoomTurnMode::Readonly] {
        let mut choice_snap = base_ro.clone();
        choice_snap.current_mode = mode;
        choice_snap.batch_messages[0].has_choice_block = true;
        let dec = parse_handoff_decision(
            r#"{"decision":"handoff","next_vendor":"agy","reason":"continue"}"#,
            &choice_snap,
        )
        .unwrap();
        assert_eq!(dec.decision, HandoffAction::Handoff);
        assert_eq!(dec.next_vendor, Some(Vendor::Agy));
        assert!(!dec.allow_write);

        choice_snap.recent_messages = std::mem::take(&mut choice_snap.batch_messages);
        let dec = parse_handoff_decision(
            r#"{"decision":"handoff","next_vendor":"agy","allow_write":true,"reason":"continue"}"#,
            &choice_snap,
        )
        .unwrap();
        assert_eq!(dec.decision, HandoffAction::AskUser);
        assert!(dec.reason.contains("choice card"));
    }
}

/// "你们两个讨论一下" gets one real exchange, whatever the arbiter model says (2026-12-22).
#[tokio::test]
async fn a_requested_discussion_always_gets_a_first_exchange() {
    struct Fixed(&'static str);
    impl parley_core::arbiter::MockArbiterTransport for Fixed {
        fn complete<'a>(
            &'a self,
            _system: String,
            _user: String,
            _timeout: Duration,
        ) -> parley_core::arbiter::ArbiterFuture<'a, parley_core::Result<String>> {
            Box::pin(async move { Ok(self.0.to_string()) })
        }
    }
    let reply = |id: i64, sender: &str, text: &str, card: bool| RecentMessageSummary {
        msg_id: id,
        sender: sender.to_string(),
        mode: RoomTurnMode::Readonly,
        status: RoomMessageStatus::Done,
        content_excerpt: text.to_string(),
        mentions: vec![],
        has_choice_block: card,
        changed_files: vec![],
    };
    let base = HandoffSnapshot {
        room_id: "rm_talk".to_string(),
        has_repo: false,
        collab_mode: RoomCollabMode::Discuss,
        current_mode: RoomTurnMode::Readonly,
        user_requested_readonly: false,
        enabled_vendors: vec![Vendor::Claude, Vendor::Agy],
        current_round: 0,
        max_rounds: 0,
        user_message_excerpt: "你们两个讨论一下怎么修复吧".to_string(),
        batch_messages: vec![reply(1, "claude", "分两批修", true), reply(2, "agy", "缓存要挪", false)],
        recent_messages: vec![],
        blocked_vendors: vec![],
    };
    let tmp = TempDir::new().unwrap();
    let mut cfg = ParleyConfig::new(tmp.path().to_path_buf());
    cfg.arbiter.mode = ArbiterMode::Cli;
    cfg.arbiter.cli = ArbiterCliConfig::default_for_vendor(Vendor::Agy);
    let svc = ArbiterService::new(Arc::new(RwLock::new(cfg)), None);
    svc.set_mock_transport(Some(Arc::new(Fixed(r#"{"decision":"ask_user","reason":"等用户选"}"#))));

    // The one without the card answers; an empty reply goes first; a blocked member is passed over.
    let d = svc.decide_handoff(&base).await.decision;
    assert_eq!((d.decision, d.next_vendor, d.allow_write), (HandoffAction::Handoff, Some(Vendor::Agy), false));
    assert!(d.focus_note.contains("互相讨论"));
    let mut empty = base.clone();
    empty.batch_messages = vec![reply(1, "claude", "", false), reply(2, "agy", "缓存要挪", false)];
    assert_eq!(svc.decide_handoff(&empty).await.decision.next_vendor, Some(Vendor::Claude));
    empty.blocked_vendors = vec![Vendor::Claude];
    assert_eq!(svc.decide_handoff(&empty).await.decision.next_vendor, Some(Vendor::Agy));

    // Everything else stays the arbiter's call.
    let asks_user = [
        HandoffSnapshot { current_round: 1, ..base.clone() },
        HandoffSnapshot { current_mode: RoomTurnMode::Write, ..base.clone() },
        HandoffSnapshot { user_message_excerpt: "你们怎么看？".to_string(), ..base.clone() },
        HandoffSnapshot { user_message_excerpt: "不用讨论了，直接给结论".to_string(), ..base.clone() },
        HandoffSnapshot { batch_messages: vec![reply(2, "agy", "缓存要挪", false)], ..base.clone() },
    ];
    for snap in asks_user {
        assert_eq!(svc.decide_handoff(&snap).await.decision.decision, HandoffAction::AskUser, "{snap:?}");
    }
}

#[test]
fn audit_68_4_6_7_8_9_entry_clamps_focus_filter_lang_detection_and_truncation_bounds() {
    // #68 #4: Sequential clamps in `parse_entry_decision` preserve BOTH clamp notes even on long
    // CJK (>=280 chars) and ASCII (>=260 chars) reasons, without duplicating `规则限制：` / `policy clamp:`.
    let zh_snap = EntrySnapshot {
        room_id: "rm_c4".to_string(),
        room_title: "Clamp".to_string(),
        has_repo: true,
        is_git_repo: true,
        edit_mode: RoomEditMode::Isolated,
        auto_chat_enabled: false,
        enabled_vendors: vec![Vendor::Claude, Vendor::Codex],
        user_message: "@Claude @Codex 这次只讨论方案，不要改代码".to_string(),
        explicit_targets: vec![Vendor::Claude, Vendor::Codex],
        inflight_turns: vec![],
        recent_messages: vec![],
        active_skill_hint: None,
    };
    let long_zh_reason = "这是一段很长的中文裁判理由用于验证连续规则限制不会被截断抹除。".repeat(12);
    let raw_zh = serde_json::json!({
        "action": "single",
        "allow_write": true,
        "targets": ["claude"],
        "reason": long_zh_reason,
    })
    .to_string();
    let dec_zh = parse_entry_decision(&raw_zh, &zh_snap).unwrap();
    assert_eq!(dec_zh.action, EntryAction::Discuss);
    assert!(!dec_zh.allows_write());
    assert_eq!(dec_zh.targets, vec![Vendor::Claude, Vendor::Codex]);
    assert_eq!(dec_zh.reason.matches("规则限制：").count(), 1, "{}", dec_zh.reason);
    assert!(dec_zh.reason.contains("已关闭写入权限"), "{}", dec_zh.reason);
    assert!(dec_zh.reason.contains("已保留用户显式 @ 指定的全部成员"), "{}", dec_zh.reason);
    assert!(dec_zh.reason.chars().count() <= 300);

    let en_snap = EntrySnapshot {
        room_id: "rm_c4_en".to_string(),
        room_title: "Clamp EN".to_string(),
        has_repo: true,
        is_git_repo: true,
        edit_mode: RoomEditMode::Isolated,
        auto_chat_enabled: false,
        enabled_vendors: vec![Vendor::Claude, Vendor::Codex],
        user_message: "@Claude @Codex Only discuss the architecture".to_string(),
        explicit_targets: vec![Vendor::Claude, Vendor::Codex],
        inflight_turns: vec![],
        recent_messages: vec![],
        active_skill_hint: None,
    };
    let long_en_reason = "Detailed explanation of why a single writer could handle this task cleanly. ".repeat(5);
    let raw_en = serde_json::json!({
        "action": "single",
        "allow_write": true,
        "targets": ["claude"],
        "reason": long_en_reason,
    })
    .to_string();
    let dec_en = parse_entry_decision(&raw_en, &en_snap).unwrap();
    assert_eq!(dec_en.action, EntryAction::Discuss);
    assert_eq!(dec_en.reason.matches("policy clamp:").count(), 1, "{}", dec_en.reason);
    assert!(dec_en.reason.contains("write disabled"), "{}", dec_en.reason);
    assert!(dec_en.reason.contains("preserved all explicit @mentions"), "{}", dec_en.reason);
    assert!(dec_en.reason.chars().count() <= 300);

    // #68 #6 (entry): 1-target `ParallelDev` normalizes cleanly to writable `Single`.
    let single_par_snap = EntrySnapshot {
        room_id: "rm_p1".to_string(),
        room_title: "SinglePar".to_string(),
        has_repo: true,
        is_git_repo: true,
        edit_mode: RoomEditMode::Isolated,
        auto_chat_enabled: false,
        enabled_vendors: vec![Vendor::Claude, Vendor::Codex],
        user_message: "Implement the parser".to_string(),
        explicit_targets: vec![],
        inflight_turns: vec![],
        recent_messages: vec![],
        active_skill_hint: None,
    };
    let dec_p1 = parse_entry_decision(
        r#"{"action":"parallel_dev","targets":["claude"],"focus_notes":{"claude":"Own parser","codex":"Non-target leak"},"reason":"Claude handles it"}"#,
        &single_par_snap,
    )
    .unwrap();
    assert_eq!(dec_p1.action, EntryAction::Single);
    assert_eq!(dec_p1.targets, vec![Vendor::Claude]);
    assert!(dec_p1.allows_write());

    // #68 #7: Non-target `focus_notes` are stripped in `parse_entry_decision` even when vendor is enabled.
    assert_eq!(dec_p1.focus_notes.len(), 1);
    assert_eq!(
        dec_p1.focus_notes.get(&Vendor::Claude).map(String::as_str),
        Some("Own parser")
    );
    assert!(!dec_p1.focus_notes.contains_key(&Vendor::Codex));

    // #68 #8: `is_zh` prefers `contains_cjk(reason)` when `reason` is non-empty, falling back to
    // `contains_cjk(user_message)` only when `reason` is empty.
    let mixed_en_snap = EntrySnapshot {
        room_id: "rm_mix".to_string(),
        room_title: "Mixed".to_string(),
        has_repo: true,
        is_git_repo: true,
        edit_mode: RoomEditMode::Isolated,
        auto_chat_enabled: false,
        enabled_vendors: vec![Vendor::Claude, Vendor::Codex],
        user_message: "Only discuss the 魔刀千刃 spec".to_string(),
        explicit_targets: vec![],
        inflight_turns: vec![],
        recent_messages: vec![],
        active_skill_hint: None,
    };
    let dec_mixed_en = parse_entry_decision(
        r#"{"action":"parallel_dev","targets":["claude","codex"],"reason":"Split implementation"}"#,
        &mixed_en_snap,
    )
    .unwrap();
    assert!(
        dec_mixed_en.reason.contains("; policy clamp:") && !dec_mixed_en.reason.contains("规则限制"),
        "English reason with CJK identifier in prompt must use English clamp note: {}",
        dec_mixed_en.reason
    );

    let dec_empty_zh = parse_entry_decision(
        r#"{"action":"parallel_dev","targets":["claude","codex"],"reason":""}"#,
        &zh_snap,
    )
    .unwrap();
    assert!(
        dec_empty_zh.reason.starts_with("规则限制："),
        "empty reason with CJK user_message must fall back to Chinese clamp note: {}",
        dec_empty_zh.reason
    );

    // #68 #9: `truncate_chars` off-by-one fixed: unclamped reasons and focus_notes never exceed
    // MAX_REASON_CHARS (300) or MAX_FOCUS_NOTE_CHARS (500).
    let over_reason = "a".repeat(350);
    let over_focus = "中".repeat(550);
    let raw_over = serde_json::json!({
        "action": "single",
        "targets": ["claude"],
        "allow_write": true,
        "focus_notes": { "claude": over_focus },
        "reason": over_reason,
    })
    .to_string();
    let dec_over = parse_entry_decision(&raw_over, &single_par_snap).unwrap();
    assert_eq!(dec_over.reason.chars().count(), 300);
    assert!(dec_over.reason.ends_with('…'));
    assert_eq!(
        dec_over.focus_notes.get(&Vendor::Claude).unwrap().chars().count(),
        500
    );
    assert!(dec_over.focus_notes.get(&Vendor::Claude).unwrap().ends_with('…'));

    let fb_over = EntryDecision::fallback(&single_par_snap, "x".repeat(400));
    assert_eq!(fb_over.reason.chars().count(), 300);
    assert!(fb_over.reason.ends_with('…'));
}

#[test]
fn entry_prompt_auto_chat_vendor_neutrality_and_explicit_sequential_reordering() {
    let snap = EntrySnapshot {
        room_id: "rm_neutral".to_string(),
        room_title: "Polish".to_string(),
        has_repo: true,
        is_git_repo: true,
        edit_mode: RoomEditMode::Direct,
        auto_chat_enabled: true,
        enabled_vendors: vec![Vendor::Claude, Vendor::Agy],
        user_message: "帮我继续打磨一下特效和音效".to_string(),
        explicit_targets: vec![Vendor::Claude, Vendor::Agy],
        inflight_turns: vec![],
        recent_messages: vec![],
        active_skill_hint: None,
    };
    let (sys_e, usr_e) = build_entry_prompt(&snap);
    assert!(
        usr_e.contains("auto_chat_enabled=true"),
        "entry user prompt must surface auto_chat_enabled: {usr_e}"
    );
    assert!(
        sys_e.contains("auto_chat_enabled=true") && sys_e.contains("start_parallel_dev"),
        "entry system prompt must instruct blind parallel discuss -> autonomous upgrade: {sys_e}"
    );
    assert!(
        sys_e.contains("defer heavy final packaging") && sys_e.contains("non-final legs"),
        "entry system prompt must instruct non-final sequential_dev legs to defer packaging/E2E: {sys_e}"
    );
    assert!(
        sys_e.contains("\"<vendor>\"") && !sys_e.contains("\"targets\":[\"claude\"]"),
        "entry schema must use vendor-neutral placeholders instead of Claude-first example: {sys_e}"
    );
    assert!(sys_e.len() < 3900, "entry system prompt must fit budget: {}", sys_e.len());

    // Explicit targets `[Claude, Agy]` can be reordered by arbiter to `[Agy, Claude]` for SequentialDev
    // while strictly preserving the exact target set.
    let reordered = parse_entry_decision(
        r#"{"action":"sequential_dev","targets":["agy","claude"],"focus_notes":{"agy":"先生成资源","claude":"后接入代码"},"reason":"先产资产再集成"}"#,
        &snap,
    )
    .unwrap();
    assert_eq!(reordered.action, EntryAction::SequentialDev);
    assert_eq!(reordered.targets, vec![Vendor::Agy, Vendor::Claude]);

    // Attempting to drop or substitute an explicit target still falls back to exact explicit set.
    let dropped = parse_entry_decision(
        r#"{"action":"sequential_dev","targets":["agy"],"reason":"only agy"}"#,
        &snap,
    )
    .unwrap();
    assert_eq!(dropped.action, EntryAction::SequentialDev);
    assert_eq!(dropped.targets, vec![Vendor::Claude, Vendor::Agy]);

    // 1-target SequentialDev normalizes cleanly to writable Single.
    let mut single_snap = snap.clone();
    single_snap.explicit_targets.clear();
    let seq_single = parse_entry_decision(
        r#"{"action":"sequential_dev","targets":["agy"],"reason":"only agy edits"}"#,
        &single_snap,
    )
    .unwrap();
    assert_eq!(seq_single.action, EntryAction::Single);
    assert_eq!(seq_single.targets, vec![Vendor::Agy]);
    assert!(seq_single.allows_write());

    // Handoff prompt also uses vendor-neutral schema placeholders and non-final leg deferral.
    let ho_snap = HandoffSnapshot {
        room_id: "rm_neutral".to_string(),
        has_repo: true,
        collab_mode: RoomCollabMode::Auto,
        current_mode: RoomTurnMode::Readonly,
        user_requested_readonly: false,
        enabled_vendors: vec![Vendor::Claude, Vendor::Agy],
        current_round: 0,
        max_rounds: 3,
        user_message_excerpt: "打磨特效".to_string(),
        batch_messages: vec![],
        recent_messages: vec![],
        blocked_vendors: vec![],
    };
    let (sys_h, _) = build_handoff_prompt(&ho_snap);
    assert!(sys_h.contains("defer heavy final packaging"));
    assert!(sys_h.contains("\"<vendor_a>\"") && !sys_h.contains("[\"claude\",\"agy\"]"));
    assert!(sys_h.len() < 3900, "handoff system prompt must fit budget: {}", sys_h.len());
}
