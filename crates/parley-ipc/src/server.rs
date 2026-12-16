//! Async Windows Named Pipe IPC server bound to an in-process `ParleyEngine`.

use std::str::FromStr;
use std::sync::Arc;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::{debug, warn};

use parley_core::{
    ArbiterTestRequest, ConsultRequest, CreateRoomRequest, DelegateRequest,
    DeleteRoomMessageRequest, ForkRoomRequest, GlobalSettingsUpdate, JobFilter, ListSkillsRequest,
    MergeRequest, ParleyEngine, ParleyError, ReadRoomFileRequest, RepoConfig, ReviewRequest,
    RoomGcRequest, RoomMergeRequest, RoomSearchRequest, RoomWaitRequest, SendRoomMessageRequest,
    UnblockAction, UpdateRoomMemberRequest, UpdateRoomRequest, Vendor, WaitRequest,
};

use crate::protocol::{IpcError, IpcEventFrame, IpcRequest, IpcResponse, IpcResult};

/// Maximum incoming IPC JSON line length (16 MiB) to prevent memory exhaustion on a rogue client.
const MAX_IPC_LINE_BYTES: usize = 16 * 1024 * 1024;

/// Desktop-only commands (`app.show`) that the engine itself cannot serve.
/// Receives the command name (`"show"`); returns `true` when it was handled.
pub type AppCommandHook = Arc<dyn Fn(&str) -> bool + Send + Sync>;

pub struct IpcServerHandle {
    pub pipe_name: String,
    shutdown_tx: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl IpcServerHandle {
    pub async fn shutdown(self) {
        let _ = self.shutdown_tx.send(true);
        self.task.abort();
        let _ = self.task.await;
    }
}

pub fn start_named_pipe_server(
    engine: ParleyEngine,
    pipe_name: String,
) -> IpcResult<IpcServerHandle> {
    start_named_pipe_server_with_hook(engine, pipe_name, None)
}

#[cfg(windows)]
pub fn start_named_pipe_server_with_hook(
    engine: ParleyEngine,
    pipe_name: String,
    app_hook: Option<AppCommandHook>,
) -> IpcResult<IpcServerHandle> {
    use tokio::net::windows::named_pipe::ServerOptions;

    let initial_server = ServerOptions::new()
        .first_pipe_instance(true)
        .reject_remote_clients(true)
        .create(&pipe_name)?;

    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let pipe_for_loop = pipe_name.clone();

    let task = tokio::spawn(async move {
        let mut server = initial_server;
        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                res = server.connect() => {
                    match res {
                        Ok(()) => {
                            let connected = server;
                            match ServerOptions::new()
                                .reject_remote_clients(true)
                                .create(&pipe_for_loop)
                            {
                                Ok(next) => server = next,
                                Err(err) => {
                                    warn!("Failed to create next pipe instance for {}: {}", pipe_for_loop, err);
                                    break;
                                }
                            }
                            let eng = engine.clone();
                            let hook = app_hook.clone();
                            tokio::spawn(async move {
                                if let Err(e) = handle_connection(connected, eng, hook).await {
                                    debug!("IPC client disconnected: {}", e);
                                }
                            });
                        }
                        Err(err) => {
                            warn!("Named pipe connect error on {}: {}", pipe_for_loop, err);
                            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                        }
                    }
                }
            }
        }
    });

    Ok(IpcServerHandle {
        pipe_name,
        shutdown_tx,
        task,
    })
}

#[cfg(not(windows))]
pub fn start_named_pipe_server_with_hook(
    _engine: ParleyEngine,
    _pipe_name: String,
    _app_hook: Option<AppCommandHook>,
) -> IpcResult<IpcServerHandle> {
    Err(IpcError::Protocol(
        "Windows Named Pipe IPC server is only available on Windows".to_string(),
    ))
}

enum BoundedLineRead {
    Eof,
    Line(String),
    TooLong,
}

async fn read_bounded_line<R>(reader: &mut BufReader<R>, max_bytes: usize) -> IpcResult<BoundedLineRead>
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut buf = Vec::new();
    let n = {
        let mut limited = reader.take((max_bytes + 1) as u64);
        limited.read_until(b'\n', &mut buf).await?
    };
    if n == 0 {
        return Ok(BoundedLineRead::Eof);
    }
    if buf.len() > max_bytes {
        return Ok(BoundedLineRead::TooLong);
    }
    let line = String::from_utf8(buf)
        .map_err(|e| IpcError::Protocol(format!("Invalid UTF-8 in IPC request: {e}")))?;
    Ok(BoundedLineRead::Line(line))
}

async fn handle_connection<S>(
    stream: S,
    engine: ParleyEngine,
    app_hook: Option<AppCommandHook>,
) -> IpcResult<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut reader = BufReader::new(read_half);

    loop {
        let line = match read_bounded_line(&mut reader, MAX_IPC_LINE_BYTES).await {
            Ok(BoundedLineRead::Eof) => break,
            Ok(BoundedLineRead::Line(l)) => l,
            Ok(BoundedLineRead::TooLong) => {
                let resp = IpcResponse::err(
                    0,
                    format!("IPC request exceeds maximum line length ({MAX_IPC_LINE_BYTES} bytes)"),
                );
                let _ = write_json_line(&mut write_half, &resp).await;
                break;
            }
            Err(IpcError::Protocol(msg)) => {
                let resp = IpcResponse::err(0, msg);
                let _ = write_json_line(&mut write_half, &resp).await;
                break;
            }
            Err(e) => return Err(e),
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let req: IpcRequest = match serde_json::from_str(trimmed) {
            Ok(r) => r,
            Err(e) => {
                let resp = IpcResponse::err(0, format!("Invalid JSON request: {e}"));
                write_json_line(&mut write_half, &resp).await?;
                continue;
            }
        };

        if req.method == "events.subscribe" {
            let since_seq = req.params.get("since_seq").and_then(Value::as_i64);
            let job_id_filter = req
                .params
                .get("room_id")
                .or_else(|| req.params.get("job_id"))
                .and_then(Value::as_str)
                .map(str::to_string);

            let mut rx = engine.events().subscribe();
            let head_seq = engine.events().head_seq();
            let ack = IpcResponse::ok(
                req.id,
                json!({
                    "subscribed": true,
                    "head_seq": head_seq,
                    "job_id_filter": job_id_filter
                }),
            );
            write_json_line(&mut write_half, &ack).await?;

            let mut last_sent_seq: Option<i64> = since_seq;
            if let Some(since) = since_seq {
                if let Ok(replayed) = engine
                    .events()
                    .replay_since(since, job_id_filter.as_deref())
                {
                    for ev in replayed {
                        if let Some(seq) = ev.seq {
                            last_sent_seq = Some(last_sent_seq.map_or(seq, |prev| prev.max(seq)));
                        }
                        write_json_line(&mut write_half, &IpcEventFrame { event: ev }).await?;
                    }
                }
            }

            loop {
                match rx.recv().await {
                    Ok(ev) => {
                        if let (Some(seq), Some(last)) = (ev.seq, last_sent_seq) {
                            if seq <= last {
                                continue;
                            }
                        }
                        if let Some(ref f) = job_id_filter {
                            if !ev.job_id.is_empty() && &ev.job_id != f {
                                continue;
                            }
                        }
                        if let Some(seq) = ev.seq {
                            last_sent_seq = Some(last_sent_seq.map_or(seq, |prev| prev.max(seq)));
                        }
                        if write_json_line(&mut write_half, &IpcEventFrame { event: ev })
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
            break;
        }

        if req.method == "app.show" {
            let resp = match &app_hook {
                Some(hook) if hook("show") => IpcResponse::ok(req.id, json!({ "shown": true })),
                _ => IpcResponse::err(
                    req.id,
                    "This Parley instance has no desktop window to show.".to_string(),
                ),
            };
            write_json_line(&mut write_half, &resp).await?;
            continue;
        }

        let resp = match dispatch_request(&engine, &req.method, req.params).await {
            Ok(val) => IpcResponse::ok(req.id, val),
            Err(err) => IpcResponse::err(req.id, err.to_string()),
        };
        write_json_line(&mut write_half, &resp).await?;
    }

    Ok(())
}

async fn write_json_line<W, T>(writer: &mut W, msg: &T) -> IpcResult<()>
where
    W: tokio::io::AsyncWrite + Unpin,
    T: serde::Serialize,
{
    let mut bytes = serde_json::to_vec(msg)?;
    bytes.push(b'\n');
    writer.write_all(&bytes).await?;
    writer.flush().await?;
    Ok(())
}

fn require_str<'a>(params: &'a Value, key: &str) -> parley_core::Result<&'a str> {
    params
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| ParleyError::InvalidInput(format!("Missing required string `{key}`")))
}

async fn dispatch_request(
    engine: &ParleyEngine,
    method: &str,
    params: Value,
) -> parley_core::Result<Value> {
    match method {
        "health" => Ok(serde_json::to_value(engine.health()?)?),
        "doctor" => {
            let eng = engine.clone();
            let report = tokio::task::spawn_blocking(move || eng.doctor())
                .await
                .map_err(|e| ParleyError::Runner(e.to_string()))??;
            Ok(serde_json::to_value(report)?)
        }
        "usage" => {
            let refresh = params
                .get("refresh")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let repo_path = params
                .get("repo_path")
                .and_then(Value::as_str)
                .map(str::to_string);
            let eng = engine.clone();
            let snap = tokio::task::spawn_blocking(move || eng.usage(refresh, repo_path.as_deref()))
                .await
                .map_err(|e| ParleyError::Runner(e.to_string()))??;
            Ok(serde_json::to_value(snap)?)
        }
        "models.list" => Ok(serde_json::to_value(engine.model_catalog())?),
        "skills.list" | "rooms.skills.list" => {
            let req: ListSkillsRequest = if params.is_null() {
                ListSkillsRequest::default()
            } else {
                serde_json::from_value(params)?
            };
            Ok(serde_json::to_value(engine.list_skills(req).await?)?)
        }
        "models.refresh" => {
            let vendor = match params.get("vendor").and_then(Value::as_str) {
                Some(s) if !s.trim().is_empty() => Some(Vendor::from_str(s)?),
                _ => None,
            };
            let force = params
                .get("force")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(serde_json::to_value(
                engine.refresh_model_catalog(vendor, force).await,
            )?)
        }
        "stats" => {
            let repo_path = params.get("repo_path").and_then(Value::as_str);
            Ok(serde_json::to_value(engine.stats(repo_path)?)?)
        }
        "settings.get" | "config.get" => Ok(serde_json::to_value(engine.settings())?),
        "settings.update" | "config.update" => {
            let req: GlobalSettingsUpdate = serde_json::from_value(params)?;
            Ok(serde_json::to_value(engine.update_settings(req)?)?)
        }
        "arbiter.test" => {
            let req = if params.is_null() || params.as_object().is_some_and(|m| m.is_empty()) {
                None
            } else {
                Some(serde_json::from_value::<ArbiterTestRequest>(params)?)
            };
            Ok(serde_json::to_value(
                engine.test_arbiter_connection(req).await,
            )?)
        }
        "system.gc" | "storage.gc" => {
            let req: RoomGcRequest = if params.is_null() {
                RoomGcRequest::default()
            } else {
                serde_json::from_value(params)?
            };
            Ok(serde_json::to_value(engine.gc_storage(req).await?)?)
        }
        "system.update.check" => {
            let force = params
                .get("force")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let eng = engine.clone();
            let res = tokio::task::spawn_blocking(move || eng.check_for_updates(force))
                .await
                .map_err(|e| ParleyError::Update(e.to_string()))??;
            Ok(serde_json::to_value(res)?)
        }
        "system.update.download" => {
            let force = params
                .get("force")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let eng = engine.clone();
            let val = tokio::task::spawn_blocking(move || -> parley_core::Result<Value> {
                let check = eng.check_for_updates(force)?;
                if !check.update_available {
                    return Ok(json!({ "check": check, "staged": Value::Null }));
                }
                let staged = eng.download_update(&check)?;
                Ok(json!({ "check": check, "staged": staged }))
            })
            .await
            .map_err(|e| ParleyError::Update(e.to_string()))??;
            Ok(val)
        }
        "repos.list" => {
            let eng = engine.clone();
            let repos = tokio::task::spawn_blocking(move || eng.list_repos())
                .await
                .map_err(|e| ParleyError::Runner(e.to_string()))??;
            Ok(json!({ "repos": repos }))
        }
        "repos.register" => {
            let path = require_str(&params, "path")?.to_string();
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let eng = engine.clone();
            let rec = tokio::task::spawn_blocking(move || eng.register_repo(&path, &name))
                .await
                .map_err(|e| ParleyError::Runner(e.to_string()))??;
            Ok(serde_json::to_value(rec)?)
        }
        "repos.get" => {
            let repo_id = require_str(&params, "repo_id")?.to_string();
            let eng = engine.clone();
            let rec = tokio::task::spawn_blocking(move || eng.get_repo(&repo_id))
                .await
                .map_err(|e| ParleyError::Runner(e.to_string()))??;
            Ok(serde_json::to_value(rec)?)
        }
        "repos.delete" => {
            let repo_id = require_str(&params, "repo_id")?.to_string();
            let id_for_call = repo_id.clone();
            let eng = engine.clone();
            let deleted = tokio::task::spawn_blocking(move || eng.delete_repo(&id_for_call))
                .await
                .map_err(|e| ParleyError::Runner(e.to_string()))??;
            Ok(json!({ "deleted": deleted, "repo_id": repo_id }))
        }
        "repos.config.update" => {
            let cfg_val = params.get("config").cloned().unwrap_or(Value::Null);
            let cfg: RepoConfig = serde_json::from_value(cfg_val)?;
            let eng = engine.clone();
            if let Some(repo_id) = params
                .get("repo_id")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string)
            {
                let id_for_call = repo_id.clone();
                let (path, saved) =
                    tokio::task::spawn_blocking(move || eng.update_repo_config(&id_for_call, cfg))
                        .await
                        .map_err(|e| ParleyError::Runner(e.to_string()))??;
                Ok(json!({
                    "repo_id": repo_id,
                    "config_path": path.to_string_lossy(),
                    "config": saved
                }))
            } else {
                let repo_path = params
                    .get("path")
                    .or_else(|| params.get("repo_path"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| {
                        ParleyError::InvalidInput("Missing required string `repo_id`".to_string())
                    })?
                    .to_string();
                let p_for_call = repo_path.clone();
                let (path, saved) = tokio::task::spawn_blocking(move || {
                    eng.update_repo_local_config(std::path::Path::new(&p_for_call), cfg)
                })
                .await
                .map_err(|e| ParleyError::Runner(e.to_string()))??;
                Ok(json!({
                    "path": repo_path,
                    "config_path": path.to_string_lossy(),
                    "config": saved
                }))
            }
        }
        "repos.config.clear_local" => {
            let path = params
                .get("path")
                .or_else(|| params.get("repo_path"))
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| {
                    ParleyError::InvalidInput("Missing required string `path`".to_string())
                })?
                .to_string();
            let path_for_call = path.clone();
            let eng = engine.clone();
            let cleared = tokio::task::spawn_blocking(move || {
                eng.clear_repo_local_config(std::path::Path::new(&path_for_call))
            })
            .await
            .map_err(|e| ParleyError::Runner(e.to_string()))??;
            Ok(json!({ "path": path, "cleared": cleared }))
        }
        "repos.trust_status" => {
            let path = require_str(&params, "path")?.to_string();
            let eng = engine.clone();
            let status = tokio::task::spawn_blocking(move || eng.repo_config_trust(&path))
                .await
                .map_err(|e| ParleyError::Runner(e.to_string()))??;
            Ok(serde_json::to_value(status)?)
        }
        "repos.trust" => {
            let path = require_str(&params, "path")?.to_string();
            let fingerprint = match params.get("fingerprint") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => Some(s.clone()),
                Some(_) => {
                    return Err(ParleyError::InvalidInput(
                        "`fingerprint` must be a string".to_string(),
                    ));
                }
            };
            let eng = engine.clone();
            let status = tokio::task::spawn_blocking(move || {
                eng.trust_repo_config(&path, fingerprint.as_deref())
            })
            .await
            .map_err(|e| ParleyError::Runner(e.to_string()))??;
            Ok(serde_json::to_value(status)?)
        }
        "repos.files" => {
            let repo_id = require_str(&params, "repo_id")?.to_string();
            let q = params
                .get("q")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let limit = params
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(300) as usize;
            let eng = engine.clone();
            let files = tokio::task::spawn_blocking(move || eng.list_repo_files(&repo_id, &q, limit))
                .await
                .map_err(|e| ParleyError::Runner(e.to_string()))??;
            Ok(serde_json::to_value(files)?)
        }
        "delegate" => {
            let req: DelegateRequest = serde_json::from_value(params)?;
            Ok(serde_json::to_value(engine.submit_delegate(req).await?)?)
        }
        "consult" => {
            let req: ConsultRequest = serde_json::from_value(params)?;
            Ok(serde_json::to_value(engine.submit_consult(req).await?)?)
        }
        "review" => {
            let req: ReviewRequest = serde_json::from_value(params)?;
            Ok(serde_json::to_value(engine.submit_review(req).await?)?)
        }
        "wait" => {
            let req: WaitRequest = serde_json::from_value(params)?;
            Ok(serde_json::to_value(engine.wait_for_jobs(req).await?)?)
        }
        "consults.list" => {
            let repo_path = params.get("repo_path").and_then(Value::as_str);
            let limit = params
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(30) as usize;
            Ok(json!({ "consults": engine.list_consults(repo_path, limit)? }))
        }
        "consults.get" => {
            let group_id = require_str(&params, "group_id")?;
            Ok(serde_json::to_value(engine.get_consult(group_id)?)?)
        }
        "jobs.list" => {
            let filter: JobFilter = if params.is_null() {
                JobFilter::default()
            } else {
                serde_json::from_value(params)?
            };
            Ok(json!({ "jobs": engine.list_jobs(&filter)? }))
        }
        "jobs.get" => {
            let job_id = require_str(&params, "job_id")?;
            let log_tail = params
                .get("log_tail")
                .and_then(Value::as_u64)
                .unwrap_or(60) as usize;
            Ok(serde_json::to_value(engine.get_job_detail(job_id, log_tail)?)?)
        }
        "jobs.delete" => {
            let job_id = require_str(&params, "job_id")?;
            let deleted = engine.delete_job(job_id)?;
            Ok(json!({ "deleted": deleted, "job_id": job_id }))
        }
        "jobs.log" => {
            let job_id = require_str(&params, "job_id")?;
            let tail = params
                .get("tail")
                .and_then(Value::as_u64)
                .unwrap_or(120) as usize;
            let turn_no = params.get("turn_no").and_then(Value::as_i64);
            Ok(serde_json::to_value(engine.get_job_log(job_id, tail, turn_no)?)?)
        }
        "jobs.diff" => {
            let job_id = require_str(&params, "job_id")?.to_string();
            let format = params
                .get("format")
                .and_then(Value::as_str)
                .unwrap_or("structured")
                .to_string();
            let eng = engine.clone();
            if format == "raw" {
                let raw = tokio::task::spawn_blocking(move || eng.get_job_raw_diff(&job_id))
                    .await
                    .map_err(|e| ParleyError::Git(e.to_string()))??;
                Ok(json!({ "format": "raw", "diff": raw }))
            } else {
                let diff = tokio::task::spawn_blocking(move || eng.get_job_structured_diff(&job_id))
                    .await
                    .map_err(|e| ParleyError::Git(e.to_string()))??;
                Ok(serde_json::to_value(diff)?)
            }
        }
        "jobs.patch" => {
            let job_id = require_str(&params, "job_id")?;
            Ok(json!({ "patch": engine.get_job_blocked_patch(job_id)? }))
        }
        "jobs.merge_preview" => {
            let job_id = require_str(&params, "job_id")?;
            Ok(serde_json::to_value(engine.preview_merge(job_id).await?)?)
        }
        "jobs.merge" => {
            let job_id = require_str(&params, "job_id")?;
            let req = MergeRequest {
                no_ff: params.get("no_ff").and_then(Value::as_bool).unwrap_or(true),
                cleanup_session: params
                    .get("cleanup_session")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                delete_branch: params
                    .get("delete_branch")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            };
            Ok(serde_json::to_value(engine.merge_job(job_id, req).await?)?)
        }
        "jobs.cleanup" => {
            let job_id = require_str(&params, "job_id")?;
            Ok(serde_json::to_value(engine.cleanup_job_session(job_id).await?)?)
        }
        "jobs.cancel" => {
            let job_id = require_str(&params, "job_id")?;
            let ok = engine.cancel_job(job_id).await?;
            Ok(json!({ "job_id": job_id, "cancel_requested": ok }))
        }
        "jobs.unblock" => {
            let job_id = require_str(&params, "job_id")?;
            let action_str = params
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("discard");
            let action = UnblockAction::from_str(action_str)?;
            Ok(serde_json::to_value(engine.unblock_job(job_id, action).await?)?)
        }
        "slots.list" => {
            let repo_path = params.get("repo_path").and_then(Value::as_str);
            Ok(json!({ "slots": engine.list_slots(repo_path)? }))
        }
        "slots.clear_quarantine" => {
            let repo_path = require_str(&params, "repo_path")?;
            let vendor = Vendor::from_str(require_str(&params, "vendor")?)?;
            Ok(serde_json::to_value(
                engine.clear_slot_quarantine(repo_path, vendor)?,
            )?)
        }
        "events.replay" => {
            let since_seq = params
                .get("since_seq")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let job_id = params
                .get("room_id")
                .or_else(|| params.get("job_id"))
                .and_then(Value::as_str);
            Ok(json!({ "events": engine.events().replay_since(since_seq, job_id)? }))
        }
        // --- Multi-AI Group Chat Rooms ---
        "rooms.create" => {
            let req: CreateRoomRequest = serde_json::from_value(params)?;
            let eng = engine.clone();
            let detail = tokio::task::spawn_blocking(move || eng.create_room(req))
                .await
                .map_err(|e| ParleyError::Runner(e.to_string()))??;
            Ok(serde_json::to_value(detail)?)
        }
        "rooms.list" => {
            let include_archived = params
                .get("include_archived")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let repo_path = params.get("repo_path").and_then(Value::as_str);
            Ok(json!({ "rooms": engine.list_rooms(include_archived, repo_path)? }))
        }
        "rooms.get" | "rooms.detail" => {
            let room_id = require_str(&params, "room_id")?;
            let limit = params
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(100) as usize;
            let before_msg_id = params.get("before_msg_id").and_then(Value::as_i64);
            Ok(serde_json::to_value(
                engine.get_room_detail(room_id, limit, before_msg_id)?,
            )?)
        }
        "rooms.messages.around" => {
            let room_id = require_str(&params, "room_id")?;
            let target_msg_id = params
                .get("target_msg_id")
                .or_else(|| params.get("msg_id"))
                .and_then(Value::as_i64)
                .ok_or_else(|| {
                    ParleyError::InvalidInput(
                        "Missing required integer `target_msg_id`".to_string(),
                    )
                })?;
            let before = params
                .get("before")
                .and_then(Value::as_u64)
                .unwrap_or(40) as usize;
            let after = params
                .get("after")
                .and_then(Value::as_u64)
                .unwrap_or(40) as usize;
            Ok(serde_json::to_value(engine.get_room_messages_around(
                room_id,
                target_msg_id,
                before,
                after,
            )?)?)
        }
        "rooms.messages.after" => {
            let room_id = require_str(&params, "room_id")?;
            let after_msg_id = params
                .get("after_msg_id")
                .and_then(Value::as_i64)
                .ok_or_else(|| {
                    ParleyError::InvalidInput("Missing required integer `after_msg_id`".to_string())
                })?;
            let limit = params
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(100) as usize;
            Ok(serde_json::to_value(engine.get_room_messages_after(
                room_id,
                after_msg_id,
                limit,
            )?)?)
        }
        "rooms.update" => {
            let room_id = require_str(&params, "room_id")?.to_string();
            let req: UpdateRoomRequest = serde_json::from_value(params)?;
            let eng = engine.clone();
            let updated = tokio::task::spawn_blocking(move || eng.update_room(&room_id, req))
                .await
                .map_err(|e| ParleyError::Runner(e.to_string()))??;
            Ok(serde_json::to_value(updated)?)
        }
        "rooms.member.update" => {
            let room_id = require_str(&params, "room_id")?.to_string();
            let vendor = Vendor::from_str(require_str(&params, "vendor")?)?;
            let req: UpdateRoomMemberRequest = serde_json::from_value(params)?;
            Ok(serde_json::to_value(
                engine.update_room_member(&room_id, vendor, req)?,
            )?)
        }
        "rooms.send" => {
            let req: SendRoomMessageRequest = serde_json::from_value(params)?;
            Ok(serde_json::to_value(engine.send_room_message(req).await?)?)
        }
        "rooms.stop" => {
            let room_id = require_str(&params, "room_id")?;
            if let Some(msg_id) = params.get("msg_id").and_then(Value::as_i64) {
                let stopped = engine.stop_room_message(room_id, msg_id).await?;
                Ok(json!({
                    "room_id": room_id,
                    "msg_id": msg_id,
                    "stopped": stopped,
                    "cancelled": if stopped { 1usize } else { 0usize },
                }))
            } else if let Some(vendor_s) = params
                .get("vendor")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let vendor = Vendor::from_str(vendor_s)?;
                let cancelled = engine.stop_room_member(room_id, vendor).await?;
                Ok(json!({
                    "room_id": room_id,
                    "vendor": vendor.as_str(),
                    "cancelled": cancelled,
                }))
            } else {
                let cancelled = engine.stop_room(room_id).await?;
                Ok(json!({ "room_id": room_id, "cancelled": cancelled }))
            }
        }
        "rooms.wait" => {
            let req: RoomWaitRequest = serde_json::from_value(params)?;
            Ok(serde_json::to_value(engine.wait_for_room(req).await?)?)
        }
        "rooms.reset" => {
            let room_id = require_str(&params, "room_id")?;
            let vendor = match params.get("vendor").and_then(Value::as_str) {
                Some(s) if !s.trim().is_empty() => Some(Vendor::from_str(s)?),
                _ => None,
            };
            Ok(serde_json::to_value(
                engine.reset_room_sessions(room_id, vendor).await?,
            )?)
        }
        "rooms.compact" => {
            let room_id = require_str(&params, "room_id")?;
            let vendor = Vendor::from_str(require_str(&params, "vendor")?)?;
            let force_rollover = params
                .get("force_rollover")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(serde_json::to_value(
                engine
                    .compact_room_member(room_id, vendor, force_rollover)
                    .await?,
            )?)
        }
        "rooms.delete" => {
            let room_id = require_str(&params, "room_id")?;
            Ok(serde_json::to_value(engine.delete_room(room_id).await?)?)
        }
        "rooms.message.delete" => {
            let req: DeleteRoomMessageRequest = serde_json::from_value(params)?;
            Ok(serde_json::to_value(
                engine.delete_room_message(req).await?,
            )?)
        }
        "rooms.message.rewind" => {
            let room_id = require_str(&params, "room_id")?;
            let msg_id = params
                .get("msg_id")
                .and_then(Value::as_i64)
                .ok_or_else(|| ParleyError::InvalidInput("Missing required integer `msg_id`".to_string()))?;
            Ok(serde_json::to_value(
                engine.rewind_room_message(room_id, msg_id).await?,
            )?)
        }
        "rooms.diff" => {
            let room_id = require_str(&params, "room_id")?.to_string();
            let msg_id = params
                .get("msg_id")
                .and_then(Value::as_i64)
                .ok_or_else(|| ParleyError::InvalidInput("Missing required integer `msg_id`".to_string()))?;
            let format = params
                .get("format")
                .and_then(Value::as_str)
                .unwrap_or("structured")
                .to_string();
            let eng = engine.clone();
            if format == "raw" {
                let raw = tokio::task::spawn_blocking(move || eng.get_room_message_raw_diff(&room_id, msg_id))
                    .await
                    .map_err(|e| ParleyError::Git(e.to_string()))??;
                Ok(json!({ "format": "raw", "diff": raw }))
            } else {
                let diff = tokio::task::spawn_blocking(move || eng.get_room_message_diff(&room_id, msg_id))
                    .await
                    .map_err(|e| ParleyError::Git(e.to_string()))??;
                Ok(serde_json::to_value(diff)?)
            }
        }
        "rooms.merge_preview" => {
            let room_id = require_str(&params, "room_id")?;
            let msg_id = params
                .get("msg_id")
                .and_then(Value::as_i64)
                .ok_or_else(|| ParleyError::InvalidInput("Missing required integer `msg_id`".to_string()))?;
            Ok(serde_json::to_value(
                engine.preview_room_merge(room_id, msg_id).await?,
            )?)
        }
        "rooms.merge" => {
            let room_id = require_str(&params, "room_id")?;
            let msg_id = params
                .get("msg_id")
                .and_then(Value::as_i64)
                .ok_or_else(|| ParleyError::InvalidInput("Missing required integer `msg_id`".to_string()))?;
            let req = RoomMergeRequest {
                no_ff: params.get("no_ff").and_then(Value::as_bool).unwrap_or(true),
                delete_branch: params
                    .get("delete_branch")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
            };
            Ok(serde_json::to_value(
                engine.merge_room_message(room_id, msg_id, req).await?,
            )?)
        }
        "rooms.unblock" => {
            let room_id = require_str(&params, "room_id")?;
            let msg_id = params
                .get("msg_id")
                .and_then(Value::as_i64)
                .ok_or_else(|| ParleyError::InvalidInput("Missing required integer `msg_id`".to_string()))?;
            let action_str = params
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("discard");
            let action = UnblockAction::from_str(action_str)?;
            Ok(serde_json::to_value(
                engine.unblock_room_message(room_id, msg_id, action).await?,
            )?)
        }
        "rooms.discard" => {
            let room_id = require_str(&params, "room_id")?;
            let msg_id = params
                .get("msg_id")
                .and_then(Value::as_i64)
                .ok_or_else(|| ParleyError::InvalidInput("Missing required integer `msg_id`".to_string()))?;
            Ok(serde_json::to_value(
                engine.discard_room_message(room_id, msg_id).await?,
            )?)
        }
        "rooms.revert" => {
            let room_id = require_str(&params, "room_id")?;
            let msg_id = params
                .get("msg_id")
                .and_then(Value::as_i64)
                .ok_or_else(|| ParleyError::InvalidInput("Missing required integer `msg_id`".to_string()))?;
            let force = params
                .get("force")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(serde_json::to_value(
                engine
                    .revert_room_message_with_options(room_id, msg_id, force)
                    .await?,
            )?)
        }
        "rooms.retry" => {
            let room_id = require_str(&params, "room_id")?;
            let msg_id = params
                .get("msg_id")
                .and_then(Value::as_i64)
                .ok_or_else(|| ParleyError::InvalidInput("Missing required integer `msg_id`".to_string()))?;
            let compact_before_retry = params
                .get("compact_before_retry")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(serde_json::to_value(
                engine
                    .retry_room_message_with_options(room_id, msg_id, compact_before_retry)
                    .await?,
            )?)
        }
        "rooms.clear" => {
            let room_id = require_str(&params, "room_id")?;
            let vendor = match params.get("vendor").and_then(Value::as_str) {
                Some(s) if !s.trim().is_empty() => Some(Vendor::from_str(s)?),
                _ => None,
            };
            Ok(serde_json::to_value(
                engine.clear_room_context(room_id, vendor).await?,
            )?)
        }
        "rooms.compact_context" => {
            let room_id = require_str(&params, "room_id")?;
            let vendor = match params.get("vendor").and_then(Value::as_str) {
                Some(s) if !s.trim().is_empty() => Some(Vendor::from_str(s)?),
                _ => None,
            };
            Ok(serde_json::to_value(
                engine.compact_room_context(room_id, vendor).await?,
            )?)
        }
        "rooms.fork" => {
            let req: ForkRoomRequest = serde_json::from_value(params)?;
            let eng = engine.clone();
            let res = tokio::task::spawn_blocking(move || eng.fork_room(req))
                .await
                .map_err(|e| ParleyError::Git(e.to_string()))??;
            Ok(serde_json::to_value(res)?)
        }
        "rooms.search" => {
            let req: RoomSearchRequest = serde_json::from_value(params)?;
            Ok(serde_json::to_value(engine.search_room_messages(req)?)?)
        }
        "rooms.file" => {
            let req: ReadRoomFileRequest = serde_json::from_value(params)?;
            let eng = engine.clone();
            let res = tokio::task::spawn_blocking(move || eng.read_room_file(req))
                .await
                .map_err(|e| ParleyError::Git(e.to_string()))??;
            Ok(serde_json::to_value(res)?)
        }
        "rooms.workspace_health" => {
            let room_id = require_str(&params, "room_id")?.to_string();
            let eng = engine.clone();
            let health = tokio::task::spawn_blocking(move || eng.get_room_workspace_health(&room_id))
                .await
                .map_err(|e| ParleyError::Git(e.to_string()))??;
            Ok(serde_json::to_value(health)?)
        }
        "rooms.recover_slot" => {
            let room_id = require_str(&params, "room_id")?;
            let vendor = Vendor::from_str(require_str(&params, "vendor")?)?;
            let save_patch = params
                .get("save_patch")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            Ok(serde_json::to_value(
                engine
                    .recover_room_slot(room_id, vendor, save_patch)
                    .await?,
            )?)
        }
        "rooms.abort_git_op" => {
            let room_id = require_str(&params, "room_id")?;
            let aborted_op = engine.abort_main_paused_git_op(room_id).await?;
            Ok(json!({ "room_id": room_id, "aborted_op": aborted_op }))
        }
        "rooms.init_git" => {
            let room_id = require_str(&params, "room_id")?.to_string();
            let eng = engine.clone();
            let room = tokio::task::spawn_blocking(move || eng.init_room_git_repo(&room_id))
                .await
                .map_err(|e| ParleyError::Git(e.to_string()))??;
            Ok(serde_json::to_value(room)?)
        }
        other => Err(ParleyError::InvalidInput(format!(
            "Unknown IPC method: {other}"
        ))),
    }
}
