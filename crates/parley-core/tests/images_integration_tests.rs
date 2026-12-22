use std::collections::HashMap;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use image::{ImageFormat, Rgba, RgbaImage};
use tempfile::TempDir;

use parley_core::config::ParleyConfig;
use parley_core::engine::ParleyEngine;
use parley_core::models::{
    ClaudeWritePermission, CleanupResult, JobKind, Vendor, VendorDiagnostic,
};
use parley_core::rooms::context::{build_recovery_handoff, HandoffInput, HandoffReason};
use parley_core::rooms::images::{
    ingest_room_images, is_safe_staged_image_path, remove_staged_image_if_temp,
    resolve_room_image_path, stage_clipboard_image_bytes, stage_local_image_file, MAX_IMAGE_BYTES,
};
use parley_core::rooms::storage::{NewRoomMessage, NewRoomRecord};
use parley_core::rooms::{
    CreateRoomRequest, DeleteMessageScope, DeleteRoomMessageRequest, RoomCollabMode, RoomEditMode,
    RoomGcRequest, RoomImageAttachment, RoomMessageRecord, RoomMessageStatus, RoomRecord,
    RoomSender, RoomTurnMode, RoomWaitRequest, SendRoomMessageRequest,
};
use parley_core::runners::agy::AgyRunner;
use parley_core::runners::claude::ClaudeRunner;
use parley_core::runners::codex::CodexRunner;
use parley_core::runners::{TurnRequest, TurnResult, VendorRunner};
use parley_core::storage::Storage;

fn encode_test_image(w: u32, h: u32, fmt: ImageFormat) -> Vec<u8> {
    let mut img = RgbaImage::new(w, h);
    for y in 0..h {
        for x in 0..w {
            img.put_pixel(x, y, Rgba([(x * 17) as u8, (y * 31) as u8, 180, 255]));
        }
    }
    let dyn_img = image::DynamicImage::ImageRgba8(img);
    let mut out = Vec::new();
    match fmt {
        ImageFormat::Jpeg => {
            image::DynamicImage::ImageRgb8(dyn_img.to_rgb8())
                .write_to(&mut Cursor::new(&mut out), fmt)
                .unwrap();
        }
        _ => {
            dyn_img.write_to(&mut Cursor::new(&mut out), fmt).unwrap();
        }
    }
    out
}

#[derive(Debug, Clone)]
struct CapturedImageTurn {
    vendor: Vendor,
    prompt: String,
    system_prompt: Option<String>,
    session_id: String,
    image_paths: Vec<PathBuf>,
    add_dirs: Vec<PathBuf>,
}

struct ImageMockRunner {
    vendor: Vendor,
    captured: Arc<Mutex<Vec<CapturedImageTurn>>>,
}

impl VendorRunner for ImageMockRunner {
    fn vendor(&self) -> Vendor {
        self.vendor
    }

    fn detect(&self) -> VendorDiagnostic {
        VendorDiagnostic {
            vendor: self.vendor,
            available: true,
            binary: format!("mock-{}.exe", self.vendor),
            hint: String::new(),
            claude_home: None,
            auth_initialized: Some(true),
            login_command: None,
            uses_user_config_toml: None,
            configured_model: None,
            model_provider: None,
            model_reasoning_effort: None,
            isolated_from_ide: Some(true),
            auth_method: None,
            plan_tier: None,
        }
    }

    fn run_turn(&self, req: &TurnRequest) -> parley_core::Result<TurnResult> {
        self.captured.lock().unwrap().push(CapturedImageTurn {
            vendor: self.vendor,
            prompt: req.prompt.clone(),
            system_prompt: req.system_prompt.clone(),
            session_id: req.session_id.clone(),
            image_paths: req.image_paths.clone(),
            add_dirs: req.add_dirs.clone(),
        });
        let sid = if req.session_id.is_empty() {
            format!("sid_{}_1", self.vendor.as_str())
        } else {
            req.session_id.clone()
        };
        Ok(TurnResult {
            ok: true,
            exit_code: 0,
            session_id: sid,
            raw_text: format!("{} saw {} image(s)", self.vendor.display_name(), req.image_paths.len()),
            input_tokens: 100,
            output_tokens: 20,
            duration_sec: 0.05,
            ..Default::default()
        })
    }

    fn cleanup_session(&self, session_id: &str, _worktree_path: Option<&Path>) -> CleanupResult {
        CleanupResult {
            cleaned: true,
            reason: "mock".to_string(),
            session_id: session_id.to_string(),
            removed: Vec::new(),
            errors: Vec::new(),
            exit_code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
        }
    }
}

fn build_mock_engine(tmp: &Path) -> (ParleyEngine, Arc<Mutex<Vec<CapturedImageTurn>>>) {
    let mut cfg = ParleyConfig::new(tmp.join("parley-home"));
    cfg.arbiter.mode = parley_core::config::ArbiterMode::Off;
    let captured = Arc::new(Mutex::new(Vec::new()));
    let mut runners: HashMap<Vendor, Arc<dyn VendorRunner>> = HashMap::new();
    for v in Vendor::ALL {
        runners.insert(
            v,
            Arc::new(ImageMockRunner {
                vendor: v,
                captured: captured.clone(),
            }),
        );
    }
    let engine = ParleyEngine::with_runners(cfg, runners).unwrap();
    (engine, captured)
}

fn sample_turn_request(vendor: Vendor, tmp: &Path) -> TurnRequest {
    TurnRequest {
        job_id: "j_img_test".to_string(),
        turn_no: 1,
        kind: JobKind::Consult,
        vendor,
        cwd: tmp.to_path_buf(),
        prompt: "Inspect attached image".to_string(),
        log_path: tmp.join("turn.jsonl"),
        port: 18100,
        timeout_sec: 60.0,
        session_id: String::new(),
        ephemeral: false,
        readonly: true,
        schema: None,
        model: String::new(),
        effort: String::new(),
        extra_allowed_cmds: Vec::new(),
        skip_git_repo_check: true,
        stream_partial_text: true,
        disable_all_tools: false,
        system_prompt: None,
        ephemeral_session: false,
        image_paths: Vec::new(),
        add_dirs: Vec::new(),
        extra_headless_read_dirs: Vec::new(),
        activity: Default::default(),
        cancel: None,
        on_stdout_line: None,
    }
}

#[test]
fn sqlite_legacy_migration_and_image_only_message_round_trip() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("legacy.db");

    // Seed a legacy `rooms` + `room_messages` schema WITHOUT `images_json`.
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE rooms (
                room_id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                repo_path TEXT NOT NULL DEFAULT '',
                base_branch TEXT NOT NULL DEFAULT '',
                edit_mode TEXT NOT NULL DEFAULT 'isolated',
                auto_chat_enabled INTEGER NOT NULL DEFAULT 0,
                auto_chat_max_rounds INTEGER NOT NULL DEFAULT 3,
                write_lock_sticky INTEGER NOT NULL DEFAULT 1,
                archived INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                last_message_at TEXT DEFAULT ''
            );
            CREATE TABLE room_messages (
                msg_id INTEGER PRIMARY KEY AUTOINCREMENT,
                room_id TEXT NOT NULL,
                sender_type TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'done',
                mode TEXT NOT NULL DEFAULT 'readonly',
                content_md TEXT NOT NULL DEFAULT '',
                mentions_json TEXT NOT NULL DEFAULT '[]',
                reply_to_msg_id INTEGER,
                auto_round INTEGER NOT NULL DEFAULT 0,
                attachment_json TEXT DEFAULT '',
                duration_sec REAL NOT NULL DEFAULT 0.0,
                input_tokens INTEGER NOT NULL DEFAULT 0,
                cache_read_tokens INTEGER NOT NULL DEFAULT 0,
                output_tokens INTEGER NOT NULL DEFAULT 0,
                error TEXT DEFAULT '',
                created_at TEXT NOT NULL,
                finished_at TEXT DEFAULT ''
            );",
        )
        .unwrap();
    }

    // Opening via Storage must idempotently add `images_json` and preserve round-trip data.
    let storage = Storage::open(db_path, tmp.path().join("jobs")).unwrap();
    let room = storage
        .create_room(
            &NewRoomRecord {
                room_id: "rm_legacy_1".to_string(),
                title: "Legacy Room".to_string(),
                repo_path: String::new(),
                base_branch: String::new(),
                edit_mode: RoomEditMode::Isolated,
                auto_chat_enabled: false,
                auto_chat_max_rounds: 2,
                write_lock_sticky: true,
                custom_system_prompt: String::new(),
                title_is_default: true,
                collab_mode: RoomCollabMode::Discuss,
            },
            &[Vendor::Claude, Vendor::Codex],
        )
        .unwrap();

    let att = RoomImageAttachment {
        id: "img_1".to_string(),
        filename: "ui-bug.png".to_string(),
        rel_path: "attachments/img_1.png".to_string(),
        mime_type: "image/png".to_string(),
        size_bytes: 1234,
        width: Some(640),
        height: Some(480),
    };
    let inserted = storage
        .insert_room_message(&NewRoomMessage {
            room_id: room.room_id.clone(),
            sender: RoomSender::User,
            status: RoomMessageStatus::Done,
            mode: RoomTurnMode::Readonly,
            content_md: String::new(),
            mentions: Vec::new(),
            reply_to_msg_id: None,
            auto_round: 0,
            attachment: None,
            images: vec![att.clone()],
        })
        .unwrap();
    assert_eq!(inserted.images, vec![att.clone()]);

    let fetched = storage.get_room(&room.room_id).unwrap().unwrap();
    assert_eq!(fetched.last_message_preview, "[Image]");

    let delta = storage
        .list_room_delta_messages(&room.room_id, 0, inserted.msg_id)
        .unwrap();
    assert_eq!(delta.len(), 1);
    assert_eq!(delta[0].images.len(), 1);
    assert_eq!(delta[0].images[0].filename, "ui-bug.png");

    let refs = storage.list_referenced_room_image_files().unwrap();
    assert!(refs.contains(&(room.room_id.clone(), "img_1.png".to_string())));
}

#[test]
fn ingest_validation_formats_rollback_staging_and_containment() {
    let tmp = TempDir::new().unwrap();
    let src_dir = tmp.path().join("src");
    let room_data_dir = tmp.path().join("room_data");
    let staging_dir = tmp.path().join("staging");
    std::fs::create_dir_all(&src_dir).unwrap();

    // Valid PNG, JPEG, GIF, BMP
    let png_path = src_dir.join("shot.png");
    let jpg_path = src_dir.join("photo.jpg");
    let gif_path = src_dir.join("anim.gif");
    let bmp_path = src_dir.join("clip.bmp");
    std::fs::write(&png_path, encode_test_image(12, 8, ImageFormat::Png)).unwrap();
    std::fs::write(&jpg_path, encode_test_image(16, 10, ImageFormat::Jpeg)).unwrap();
    std::fs::write(&gif_path, encode_test_image(6, 6, ImageFormat::Gif)).unwrap();
    std::fs::write(&bmp_path, encode_test_image(10, 9, ImageFormat::Bmp)).unwrap();

    let ingested = ingest_room_images(
        &room_data_dir,
        &[
            png_path.to_string_lossy().to_string(),
            jpg_path.to_string_lossy().to_string(),
            gif_path.to_string_lossy().to_string(),
            bmp_path.to_string_lossy().to_string(),
        ],
    )
    .unwrap();
    assert_eq!(ingested.len(), 4);
    assert_eq!(ingested[0].mime_type, "image/png");
    assert_eq!((ingested[0].width, ingested[0].height), (Some(12), Some(8)));
    assert_eq!(ingested[1].mime_type, "image/jpeg");
    assert_eq!(ingested[2].mime_type, "image/gif");
    // BMP is transcoded to PNG during ingestion for universal CLI/UI compatibility.
    assert_eq!(ingested[3].mime_type, "image/png");
    assert!(ingested[3].rel_path.ends_with(".png"));
    assert_eq!((ingested[3].width, ingested[3].height), (Some(10), Some(9)));

    for att in &ingested {
        let resolved = resolve_room_image_path(&room_data_dir, att).unwrap();
        assert!(resolved.is_file());
    }

    // Containment checks: traversal and absolute paths rejected.
    let escape_att = RoomImageAttachment {
        id: "bad".into(),
        filename: "bad.png".into(),
        rel_path: "attachments/../outside.png".into(),
        mime_type: "image/png".into(),
        size_bytes: 10,
        width: None,
        height: None,
    };
    assert!(resolve_room_image_path(&room_data_dir, &escape_att).is_none());

    let wrong_dir_att = RoomImageAttachment {
        rel_path: "other/file.png".into(),
        ..escape_att.clone()
    };
    assert!(resolve_room_image_path(&room_data_dir, &wrong_dir_att).is_none());

    // Spoofed SVG rejected AND earlier valid image in same batch rolled back cleanly.
    let svg_path = src_dir.join("evil.png");
    std::fs::write(&svg_path, b"<svg xmlns='http://www.w3.org/2000/svg'></svg>").unwrap();
    let rollback_dir = tmp.path().join("rollback_room");
    let err = ingest_room_images(
        &rollback_dir,
        &[
            png_path.to_string_lossy().to_string(),
            svg_path.to_string_lossy().to_string(),
        ],
    )
    .unwrap_err();
    assert!(err.to_string().to_ascii_lowercase().contains("unsupported"));
    let leftover_count = std::fs::read_dir(rollback_dir.join("attachments"))
        .map(|it| it.count())
        .unwrap_or(0);
    assert_eq!(leftover_count, 0, "failed batch must roll back partial copies");

    // >6 images rejected.
    let seven: Vec<String> = (0..7)
        .map(|_| png_path.to_string_lossy().to_string())
        .collect();
    assert!(ingest_room_images(&rollback_dir, &seven).is_err());

    // Oversize file rejected.
    let big_path = src_dir.join("huge.png");
    let f = std::fs::File::create(&big_path).unwrap();
    f.set_len(MAX_IMAGE_BYTES + 1).unwrap();
    drop(f);
    assert!(ingest_room_images(&rollback_dir, &[big_path.to_string_lossy().to_string()]).is_err());

    // Clipboard staging + local staging + safe temp removal.
    let staged_clip = stage_clipboard_image_bytes(
        &staging_dir,
        &encode_test_image(8, 8, ImageFormat::Png),
        Some("clip.png"),
    )
    .unwrap();
    assert!(staged_clip.is_staged_temp);
    assert!(is_safe_staged_image_path(&staging_dir, &staged_clip.path));
    assert!(staged_clip.path.is_file());
    remove_staged_image_if_temp(&staging_dir, &staged_clip);
    assert!(!staged_clip.path.exists());

    let staged_local = stage_local_image_file(&staging_dir, &png_path).unwrap();
    assert!(!staged_local.is_staged_temp);
    assert!(!is_safe_staged_image_path(&staging_dir, &staged_local.path));
    // Must NEVER delete user's original file outside staging_dir!
    remove_staged_image_if_temp(&staging_dir, &staged_local);
    assert!(png_path.is_file());
}

#[tokio::test]
async fn room_image_attachments_end_to_end_forwarding_cleanup_and_gc() {
    let tmp = TempDir::new().unwrap();
    let (engine, captured) = build_mock_engine(tmp.path());

    let detail = engine
        .create_room(CreateRoomRequest {
            title: String::new(),
            repo_path: String::new(),
            base_branch: String::new(),
            edit_mode: parley_core::rooms::RoomEditMode::Isolated,
            members: vec![Vendor::Claude, Vendor::Codex, Vendor::Agy],
            auto_chat_enabled: false,
            auto_chat_max_rounds: Some(1),
            write_lock_sticky: false,
            custom_system_prompt: None,
            collab_mode: Some(parley_core::rooms::RoomCollabMode::Discuss),
        })
        .unwrap();
    let rid = detail.room.room_id.clone();

    let src_img = tmp.path().join("architecture_diagram.png");
    std::fs::write(&src_img, encode_test_image(20, 12, ImageFormat::Png)).unwrap();

    // 1. Image-only send (empty text) must succeed, auto-title from image stem, and forward to all 3 CLIs.
    let sent = engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: String::new(),
            images: vec![src_img.to_string_lossy().to_string()],
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(sent.user_message.images.len(), 1);
    let wait = engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 10.0,
        })
        .await
        .unwrap();
    assert!(wait.settled);

    let after_first = engine.get_room_detail(&rid, 50, None).unwrap();
    assert!(
        after_first.room.title.contains("architecture_diagram"),
        "expected auto-title from image stem, got: {}",
        after_first.room.title
    );

    let attachments_dir = engine.config_snapshot().room_attachments_dir(&rid);
    let stored_abs = resolve_room_image_path(
        &engine.config_snapshot().room_data_dir(&rid),
        &sent.user_message.images[0],
    )
    .unwrap();
    assert!(stored_abs.is_file());

    {
        let turns = captured.lock().unwrap();
        assert_eq!(turns.len(), 3);
        let claude = turns.iter().find(|t| t.vendor == Vendor::Claude).unwrap();
        let codex = turns.iter().find(|t| t.vendor == Vendor::Codex).unwrap();
        let agy = turns.iter().find(|t| t.vendor == Vendor::Agy).unwrap();

        assert!(claude.add_dirs.contains(&attachments_dir));
        assert!(claude.prompt.contains(&stored_abs.display().to_string()));
        assert!(claude.prompt.contains("Read"));

        assert_eq!(codex.image_paths, vec![stored_abs.clone()]);
        assert!(codex
            .prompt
            .contains("attached natively to this turn in order"));
        assert!(!codex.prompt.contains("use your `Read` tool"));

        assert!(agy.add_dirs.contains(&attachments_dir));
        assert!(agy.prompt.contains(&stored_abs.display().to_string()));
        assert!(agy.prompt.contains("read_file"));
    }

    // 2. Follow-up text-only turn: resumed sessions receive NO stale image_paths, while Claude/Agy
    //    KEEP `attachments_dir` in `add_dirs` for warm PTY & prompt-cache invariance.
    captured.lock().unwrap().clear();
    let _sent2 = engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "Thanks, now summarize key risks.".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    let wait2 = engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 10.0,
        })
        .await
        .unwrap();
    assert!(wait2.settled);

    {
        let turns = captured.lock().unwrap();
        assert_eq!(turns.len(), 3);
        for t in turns.iter() {
            assert!(!t.session_id.is_empty(), "expected resumed session");
            assert!(t.image_paths.is_empty(), "text-only turn must not re-send old images");
            assert!(
                t.add_dirs.contains(&attachments_dir),
                "attachments_dir must remain invariant in add_dirs across turns"
            );
        }
    }

    // 3. GC prunes stale (>10m) orphan attachments and stale (>24h) staging files,
    //    while sparing referenced attachments and fresh in-flight files.
    let orphan_old = attachments_dir.join("orphan_deadbeef.png");
    std::fs::write(&orphan_old, b"orphan_old").unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&orphan_old)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(900))
        .unwrap();

    let orphan_fresh = attachments_dir.join("orphan_inflight.png");
    std::fs::write(&orphan_fresh, b"orphan_fresh").unwrap();

    let staging_dir = engine.config_snapshot().staging_dir();
    std::fs::create_dir_all(&staging_dir).unwrap();
    let stale_staged = staging_dir.join("stale_clip.png");
    std::fs::write(&stale_staged, b"stale_staged").unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&stale_staged)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(26 * 3600))
        .unwrap();
    let fresh_staged = staging_dir.join("fresh_clip.png");
    std::fs::write(&fresh_staged, b"fresh_staged").unwrap();

    let gc_dry = engine
        .gc_storage(RoomGcRequest {
            dry_run: true,
            prune_events: false,
            prune_spills: true,
            prune_orphan_branches: false,
            prune_orphan_sessions: false,
        })
        .await
        .unwrap();
    assert!(gc_dry.pruned_spill_files >= 2);
    assert!(orphan_old.is_file());
    assert!(stale_staged.is_file());
    assert!(stored_abs.is_file());

    let gc_real = engine
        .gc_storage(RoomGcRequest {
            dry_run: false,
            prune_events: false,
            prune_spills: true,
            prune_orphan_branches: false,
            prune_orphan_sessions: false,
        })
        .await
        .unwrap();
    assert!(gc_real.pruned_spill_files >= 2);
    assert!(!orphan_old.exists(), "stale orphan attachment should be pruned");
    assert!(orphan_fresh.is_file(), "fresh (<10m) orphan must be spared against races");
    assert!(!stale_staged.exists(), "stale (>24h) staging file should be pruned");
    assert!(fresh_staged.is_file(), "fresh staging file must be preserved");
    assert!(stored_abs.is_file(), "referenced attachment must be preserved");

    // 4. Deleting the user message (`FromHere` rewind) deletes the stored attachment file.
    engine
        .delete_room_message(DeleteRoomMessageRequest {
            room_id: rid.clone(),
            msg_id: sent.user_message.msg_id,
            scope: DeleteMessageScope::FromHere,
            allow_unsettled: true,
        })
        .await
        .unwrap();
    assert!(
        !stored_abs.exists(),
        "deleting message must remove its stored image file"
    );

    // 5. Deleting the room removes the room's entire data dir including `attachments/`.
    engine.delete_room(&rid).await.unwrap();
    assert!(!engine.config_snapshot().room_data_dir(&rid).exists());
}

#[test]
fn runner_argv_builders_forward_images_and_add_dirs_correctly() {
    let tmp = TempDir::new().unwrap();
    let cfg = ParleyConfig::new(tmp.path().join("parley-home"));
    let att_dir = tmp.path().join("attachments");
    let extra_skill_dir = tmp.path().join("skill_refs");
    std::fs::create_dir_all(&att_dir).unwrap();
    std::fs::create_dir_all(&extra_skill_dir).unwrap();
    let img1 = att_dir.join("one.png");
    let img2 = att_dir.join("two.jpg");

    // --- Codex fresh & resume `-i` ordering before `--disable` and trailing `-` ---
    let codex = CodexRunner::new(cfg.clone());
    let last_msg = tmp.path().join("last.txt");
    let mut codex_req = sample_turn_request(Vendor::Codex, tmp.path());
    codex_req.image_paths = vec![img1.clone(), img2.clone()];

    for sid in ["", "019a0000-0000-7000-8000-000000000001"] {
        codex_req.session_id = sid.to_string();
        let argv = codex
            .build_argv_for_binary("codex.exe".to_string(), &codex_req, None, &last_msg)
            .unwrap();
        let disable_idx = argv.iter().position(|a| a == "--disable").unwrap();
        let i_positions: Vec<usize> = argv
            .iter()
            .enumerate()
            .filter_map(|(idx, a)| (a == "-i").then_some(idx))
            .collect();
        assert_eq!(i_positions.len(), 2, "argv={argv:?}");
        assert!(i_positions[0] < disable_idx && i_positions[1] < disable_idx);
        assert_eq!(argv[i_positions[0] + 1], img1.to_string_lossy());
        assert_eq!(argv[i_positions[1] + 1], img2.to_string_lossy());
        assert_eq!(argv.last().map(String::as_str), Some("-"));
    }

    // --- Claude `--add-dir` for `add_dirs` + conditional `extra_headless_read_dirs` ---
    let mut cfg_safe = cfg.clone();
    cfg_safe.claude_write_permission = ClaudeWritePermission::SafeWrite;
    let claude_safe = ClaudeRunner::new(cfg_safe);

    let mut claude_req = sample_turn_request(Vendor::Claude, tmp.path());
    claude_req.add_dirs = vec![att_dir.clone(), att_dir.clone()]; // duplicate should dedup
    claude_req.extra_headless_read_dirs = vec![extra_skill_dir.clone()];
    let argv_safe = claude_safe
        .build_argv_for_binary_with_user_claude_dir(
            "claude.exe".to_string(),
            &claude_req,
            "11111111-2222-3333-4444-555555555555",
            Path::new("nonexistent_managed_mcp.json"),
            None,
        )
        .unwrap();
    let setting_src_idx = argv_safe
        .iter()
        .position(|a| a == "--setting-sources")
        .unwrap();
    let add_dir_vals: Vec<(usize, &str)> = argv_safe
        .iter()
        .enumerate()
        .filter_map(|(i, a)| (a == "--add-dir").then(|| (i, argv_safe[i + 1].as_str())))
        .collect();
    assert_eq!(add_dir_vals.len(), 2, "expected deduped add_dirs + extra_headless_read_dirs: {argv_safe:?}");
    assert!(add_dir_vals.iter().all(|(i, _)| *i < setting_src_idx));

    // FullAccess omits `extra_headless_read_dirs`, keeping only `add_dirs`.
    let mut cfg_full = cfg.clone();
    cfg_full.claude_write_permission = ClaudeWritePermission::FullAccess;
    let claude_full = ClaudeRunner::new(cfg_full);
    let argv_full = claude_full
        .build_argv_for_binary_with_user_claude_dir(
            "claude.exe".to_string(),
            &claude_req,
            "11111111-2222-3333-4444-555555555555",
            Path::new("nonexistent_managed_mcp.json"),
            None,
        )
        .unwrap();
    let add_dir_full_count = argv_full.iter().filter(|a| *a == "--add-dir").count();
    assert_eq!(add_dir_full_count, 1, "FullAccess should only emit add_dirs: {argv_full:?}");

    // disable_all_tools emits zero `--add-dir`.
    let mut claude_notools = claude_req;
    claude_notools.disable_all_tools = true;
    let argv_notools = claude_safe
        .build_argv_for_binary_with_user_claude_dir(
            "claude.exe".to_string(),
            &claude_notools,
            "11111111-2222-3333-4444-555555555555",
            Path::new("nonexistent_managed_mcp.json"),
            None,
        )
        .unwrap();
    assert!(!argv_notools.iter().any(|a| a == "--add-dir"));

    // --- Agy repeatable `--add-dir` ---
    let agy = AgyRunner::new(cfg);
    let mut agy_req = sample_turn_request(Vendor::Agy, tmp.path());
    agy_req.add_dirs = vec![att_dir.clone(), extra_skill_dir.clone()];
    let agy_argv = agy.build_stream_argv_for_binary("agy.exe".to_string(), &agy_req, None);
    let agy_add_dirs: Vec<&str> = agy_argv
        .iter()
        .enumerate()
        .filter_map(|(i, a)| (a == "--add-dir").then(|| agy_argv[i + 1].as_str()))
        .collect();
    assert_eq!(agy_add_dirs.len(), 2, "agy_argv={agy_argv:?}");

    agy_req.disable_all_tools = true;
    let agy_argv_notools = agy.build_stream_argv_for_binary("agy.exe".to_string(), &agy_req, None);
    assert!(!agy_argv_notools.iter().any(|a| a == "--add-dir"));
}

#[test]
fn historical_handoff_uses_concise_markers_without_leaking_paths() {
    let tmp = TempDir::new().unwrap();
    let room_data_dir = tmp.path().join("room_data");
    let room = RoomRecord {
        room_id: "rm_hist".into(),
        title: "Hist".into(),
        repo_path: String::new(),
        base_branch: String::new(),
        edit_mode: RoomEditMode::Isolated,
        auto_chat_enabled: false,
        auto_chat_max_rounds: 1,
        write_lock_sticky: false,
        archived: false,
        created_at: String::new(),
        updated_at: String::new(),
        last_message_at: String::new(),
        message_count: 1,
        last_message_preview: String::new(),
        active_run_count: 0,
        auto_chat_round: 0,
        custom_system_prompt: String::new(),
        title_is_default: false,
        is_git_repo: false,
        has_git_head: false,
        collab_mode: RoomCollabMode::Discuss,
    };
    let old_msg = RoomMessageRecord {
        msg_id: 1,
        display_seq: Some(1),
        room_id: "rm_hist".into(),
        sender: RoomSender::User,
        status: RoomMessageStatus::Done,
        mode: RoomTurnMode::Readonly,
        content_md: "Old screenshot".into(),
        mentions: Vec::new(),
        reply_to_msg_id: None,
        auto_round: 0,
        attachment: None,
        images: vec![RoomImageAttachment {
            id: "old1".into(),
            filename: "legacy_screen.png".into(),
            rel_path: "attachments/old1.png".into(),
            mime_type: "image/png".into(),
            size_bytes: 512,
            width: Some(100),
            height: Some(80),
        }],
        steps: Vec::new(),
        duration_sec: 0.0,
        input_tokens: 0,
        cache_read_tokens: 0,
        output_tokens: 0,
        error: String::new(),
        created_at: String::new(),
        finished_at: String::new(),
    };
    let handoff = build_recovery_handoff(&HandoffInput {
        room: &room,
        enabled_members: &[Vendor::Claude, Vendor::Codex],
        messages: &[old_msg],
        latest_diff: None,
        spill_dir: None,
        target_can_read_files: true,
        target_vendor: Vendor::Claude,
        reason: HandoffReason::RoomFork,
        room_data_dir: Some(room_data_dir.as_path()),
        active_images: &[],
    });
    assert!(handoff.text.contains("[Attached images: legacy_screen.png]"));
    assert!(
        !handoff.text.contains("attachments/old1.png") && !handoff.text.contains("attachments\\old1.png"),
        "non-active historical handoff must not leak local paths: {}",
        handoff.text
    );
}

#[tokio::test]
async fn fresh_session_receives_earlier_unseen_user_images_behind_newer_text_message() {
    let tmp = TempDir::new().unwrap();
    let (engine, captured) = build_mock_engine(tmp.path());
    let detail = engine
        .create_room(CreateRoomRequest {
            title: "Fresh Handoff Unseen Image".to_string(),
            repo_path: String::new(),
            base_branch: String::new(),
            members: vec![Vendor::Claude, Vendor::Codex],
            edit_mode: RoomEditMode::Isolated,
            collab_mode: Some(RoomCollabMode::Discuss),
            auto_chat_enabled: false,
            auto_chat_max_rounds: Some(0),
            write_lock_sticky: false,
            custom_system_prompt: None,
        })
        .unwrap();
    let rid = detail.room.room_id.clone();

    let shot = tmp.path().join("early_bug.png");
    std::fs::write(&shot, encode_test_image(12, 10, ImageFormat::Png)).unwrap();

    // Msg #1: User sends image targeting ONLY Codex.
    let sent1 = engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Codex inspect this".to_string(),
            targets: vec![Vendor::Codex],
            images: vec![shot.to_string_lossy().to_string()],
            ..Default::default()
        })
        .await
        .unwrap();
    let wait1 = engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 10.0,
        })
        .await
        .unwrap();
    assert!(wait1.settled);

    let stored_abs = resolve_room_image_path(
        &engine.config_snapshot().room_data_dir(&rid),
        &sent1.user_message.images[0],
    )
    .unwrap();

    // Msg #2: User sends text-only follow-up targeting Claude (e.g. handoff / quota resume).
    // Claude has no warm session yet (`all_prior.len() > 1` -> `HandoffReason::SessionRecovered`),
    // and MUST still receive msg #1's unseen image!
    captured.lock().unwrap().clear();
    let _sent2 = engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude please check the screenshot above".to_string(),
            targets: vec![Vendor::Claude],
            ..Default::default()
        })
        .await
        .unwrap();
    let wait2 = engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 10.0,
        })
        .await
        .unwrap();
    assert!(wait2.settled);

    let turns = captured.lock().unwrap();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].vendor, Vendor::Claude);
    assert_eq!(turns[0].image_paths, vec![stored_abs.clone()]);
    assert!(
        turns[0].prompt.contains(&stored_abs.display().to_string()),
        "Claude fresh handoff must include earlier unseen image path: {}",
        turns[0].prompt
    );
}

#[tokio::test]
async fn rewind_room_message_restores_staged_images_before_deleting_attachments() {
    let tmp = TempDir::new().unwrap();
    let (engine, _captured) = build_mock_engine(tmp.path());
    let detail = engine
        .create_room(CreateRoomRequest {
            title: "Rewind Image Restore".to_string(),
            repo_path: String::new(),
            base_branch: String::new(),
            members: vec![Vendor::Claude],
            edit_mode: RoomEditMode::Isolated,
            collab_mode: Some(RoomCollabMode::Discuss),
            auto_chat_enabled: false,
            auto_chat_max_rounds: Some(0),
            write_lock_sticky: false,
            custom_system_prompt: None,
        })
        .unwrap();
    let rid = detail.room.room_id.clone();

    let shot1 = tmp.path().join("rewind_me.png");
    let shot2 = tmp.path().join("delete_me.png");
    std::fs::write(&shot1, encode_test_image(14, 12, ImageFormat::Png)).unwrap();
    std::fs::write(&shot2, encode_test_image(10, 10, ImageFormat::Png)).unwrap();

    let sent1 = engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: String::new(), // image-only user message
            images: vec![shot1.to_string_lossy().to_string()],
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        engine
            .wait_for_room(RoomWaitRequest {
                room_id: rid.clone(),
                timeout_sec: 10.0,
            })
            .await
            .unwrap()
            .settled
    );
    let orig_att_path = resolve_room_image_path(
        &engine.config_snapshot().room_data_dir(&rid),
        &sent1.user_message.images[0],
    )
    .unwrap();
    assert!(orig_att_path.is_file());

    // Plain delete on a second image message must NOT leak staged restored_images.
    let sent2 = engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "delete target".to_string(),
            images: vec![shot2.to_string_lossy().to_string()],
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        engine
            .wait_for_room(RoomWaitRequest {
                room_id: rid.clone(),
                timeout_sec: 10.0,
            })
            .await
            .unwrap()
            .settled
    );
    let del_res = engine
        .delete_room_message(DeleteRoomMessageRequest {
            room_id: rid.clone(),
            msg_id: sent2.user_message.msg_id,
            scope: DeleteMessageScope::Turn,
            allow_unsettled: true,
        })
        .await
        .unwrap();
    assert!(del_res.restored_images.is_empty());

    // Rewind on sent1 MUST return staged copies in `restored_images` while removing room files.
    let rewind_res = engine
        .rewind_room_message(&rid, sent1.user_message.msg_id)
        .await
        .unwrap();
    assert!(!orig_att_path.exists(), "original room attachment must be unlinked");
    assert_eq!(rewind_res.restored_images.len(), 1);
    let restored = &rewind_res.restored_images[0];
    assert!(restored.is_staged_temp);
    assert_eq!(restored.filename, "rewind_me.png");
    assert_eq!(restored.width, Some(14));
    assert_eq!(restored.height, Some(12));
    assert!(restored.path.is_file());
    assert!(is_safe_staged_image_path(
        &engine.config_snapshot().staging_dir(),
        &restored.path
    ));
}

#[tokio::test]
async fn multi_message_burst_caps_at_max_active_turn_images_with_synced_codex_numbering() {
    let tmp = TempDir::new().unwrap();
    let (engine, captured) = build_mock_engine(tmp.path());
    let detail = engine
        .create_room(CreateRoomRequest {
            title: "Multi Message Cap Sync".to_string(),
            repo_path: String::new(),
            base_branch: String::new(),
            members: vec![Vendor::Claude, Vendor::Codex],
            edit_mode: RoomEditMode::Isolated,
            collab_mode: Some(RoomCollabMode::Discuss),
            auto_chat_enabled: false,
            auto_chat_max_rounds: Some(0),
            write_lock_sticky: false,
            custom_system_prompt: None,
        })
        .unwrap();
    let rid = detail.room.room_id.clone();

    // Send 3 messages x 5 images = 15 images targeting ONLY Claude (Codex has not seen any yet).
    for batch in 0..3 {
        let mut paths = Vec::new();
        for idx in 0..5 {
            let p = tmp.path().join(format!("b{batch}_i{idx}.png"));
            std::fs::write(&p, encode_test_image(8, 8, ImageFormat::Png)).unwrap();
            paths.push(p.to_string_lossy().to_string());
        }
        engine
            .send_room_message(SendRoomMessageRequest {
                room_id: rid.clone(),
                text: format!("@Claude batch {batch}"),
                targets: vec![Vendor::Claude],
                images: paths,
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(
            engine
                .wait_for_room(RoomWaitRequest {
                    room_id: rid.clone(),
                    timeout_sec: 10.0,
                })
                .await
                .unwrap()
                .settled
        );
    }

    // Now trigger Codex: 15 unseen images -> capped at 12 (`MAX_ACTIVE_TURN_IMAGES`).
    captured.lock().unwrap().clear();
    engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Codex review all batches".to_string(),
            targets: vec![Vendor::Codex],
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        engine
            .wait_for_room(RoomWaitRequest {
                room_id: rid.clone(),
                timeout_sec: 10.0,
            })
            .await
            .unwrap()
            .settled
    );

    let turns = captured.lock().unwrap();
    assert_eq!(turns.len(), 1);
    let codex = &turns[0];
    assert_eq!(codex.vendor, Vendor::Codex);
    assert_eq!(codex.image_paths.len(), parley_core::MAX_ACTIVE_TURN_IMAGES);
    assert!(codex.prompt.contains("1. b0_i0.png"), "{}", codex.prompt);
    assert!(codex.prompt.contains("6. b1_i0.png"), "{}", codex.prompt);
    assert!(codex.prompt.contains("12. b2_i1.png"), "{}", codex.prompt);
    assert!(
        !codex.prompt.contains("13. b2_i2.png"),
        "capped images must not be numbered as natively attached: {}",
        codex.prompt
    );
    assert!(
        codex.prompt.contains("per-turn cap reached): b2_i2.png, b2_i3.png, b2_i4.png"),
        "capped overflow images must be clearly marked omitted: {}",
        codex.prompt
    );
}

#[tokio::test]
async fn claude_freezes_project_skills_catalog_on_turn1_and_ignores_mid_session_skill_changes() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("proj");
    let skill_alpha_dir = repo.join(".claude").join("skills").join("alpha");
    std::fs::create_dir_all(&skill_alpha_dir).unwrap();
    std::fs::write(
        skill_alpha_dir.join("SKILL.md"),
        "---\nname: alpha\ndescription: Alpha project skill\n---\nDo alpha steps.\n",
    )
    .unwrap();

    let (engine, captured) = build_mock_engine(tmp.path());
    let detail = engine
        .create_room(CreateRoomRequest {
            title: "Frozen Claude Skills".to_string(),
            repo_path: repo.to_string_lossy().to_string(),
            base_branch: String::new(),
            members: vec![Vendor::Claude],
            edit_mode: RoomEditMode::Direct,
            collab_mode: Some(RoomCollabMode::Discuss),
            auto_chat_enabled: false,
            auto_chat_max_rounds: Some(0),
            write_lock_sticky: false,
            custom_system_prompt: None,
        })
        .unwrap();
    let rid = detail.room.room_id.clone();

    // Turn 1: Claude freezes `<parley-project-skills>` containing `alpha` into `frozen_system_prompt`.
    engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "Hello Claude".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        engine
            .wait_for_room(RoomWaitRequest {
                room_id: rid.clone(),
                timeout_sec: 10.0,
            })
            .await
            .unwrap()
            .settled
    );
    let turn1_sp = captured.lock().unwrap()[0]
        .system_prompt
        .clone()
        .expect("Turn 1 system prompt");
    assert!(turn1_sp.contains("<parley-project-skills>"), "{turn1_sp}");
    assert!(turn1_sp.contains("alpha"), "{turn1_sp}");

    // Add a new skill `beta` mid-session!
    let skill_beta_dir = repo.join(".claude").join("skills").join("beta");
    std::fs::create_dir_all(&skill_beta_dir).unwrap();
    std::fs::write(
        skill_beta_dir.join("SKILL.md"),
        "---\nname: beta\ndescription: Added mid-session\n---\nDo beta steps.\n",
    )
    .unwrap();

    // Turn 2 (resumed): Claude's `system_prompt` MUST remain byte-identical to Turn 1!
    captured.lock().unwrap().clear();
    engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "Second turn".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        engine
            .wait_for_room(RoomWaitRequest {
                room_id: rid.clone(),
                timeout_sec: 10.0,
            })
            .await
            .unwrap()
            .settled
    );
    let turn2 = &captured.lock().unwrap()[0];
    assert!(!turn2.session_id.is_empty());
    assert_eq!(
        turn2.system_prompt.as_deref(),
        Some(turn1_sp.as_str()),
        "resumed Claude system_prompt must remain byte-identical after mid-session skill additions"
    );
    assert!(!turn2.system_prompt.as_deref().unwrap_or("").contains("beta"));
}

#[tokio::test]
async fn bare_skill_with_attached_image_populates_arguments_with_image_markers() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("ui-proj");
    let skill_dir = repo.join(".claude").join("skills").join("reviewui");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: reviewui\ndescription: Review UI mockup\n---\nInspect target: $ARGUMENTS\n",
    )
    .unwrap();

    let mockup = tmp.path().join("mockup.png");
    std::fs::write(&mockup, encode_test_image(12, 12, ImageFormat::Png)).unwrap();

    let (engine, captured) = build_mock_engine(tmp.path());
    let detail = engine
        .create_room(CreateRoomRequest {
            title: "Bare Skill With Image".to_string(),
            repo_path: repo.to_string_lossy().to_string(),
            base_branch: String::new(),
            members: vec![Vendor::Claude],
            edit_mode: RoomEditMode::Direct,
            collab_mode: Some(RoomCollabMode::Discuss),
            auto_chat_enabled: false,
            auto_chat_max_rounds: Some(0),
            write_lock_sticky: false,
            custom_system_prompt: None,
        })
        .unwrap();
    let rid = detail.room.room_id.clone();

    engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "/reviewui".to_string(),
            images: vec![mockup.to_string_lossy().to_string()],
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        engine
            .wait_for_room(RoomWaitRequest {
                room_id: rid.clone(),
                timeout_sec: 10.0,
            })
            .await
            .unwrap()
            .settled
    );

    let turns = captured.lock().unwrap();
    assert_eq!(turns.len(), 1);
    assert!(
        turns[0]
            .prompt
            .contains("Inspect target: [Attached images: mockup.png]"),
        "bare /skill with attached image must substitute image markers into $ARGUMENTS: {}",
        turns[0].prompt
    );
}
