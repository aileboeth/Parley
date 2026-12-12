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
