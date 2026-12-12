//! Native `parley` CLI (`parley.exe`).
//!
//! Connects to the running `parley-desktop` main workbench over Windows Named Pipe IPC
//! (zero port contention, immune to HTTP_PROXY), or runs in-process with `--standalone`.

use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Instant;

use clap::{Parser, Subcommand};
use serde_json::{json, Value};

use parley_core::{
    default_parley_home, normalize_path, ConsultRequest, DelegateRequest, JobFilter, JobKind,
    JobRecord, MergeRequest, ParleyConfig, ParleyEngine, ParleyError, ReviewRequest,
    UnblockAction, Vendor,
    WaitMode, WaitRequest,
};
use parley_ipc::{normalize_pipe_name, pipe_name_for_home, IpcClient};

#[derive(Parser, Debug)]
#[command(
    name = "parley",
    version,
    about = "Parley native multi-agent coding workbench CLI"
)]
struct Cli {
    /// Override Parley data home (default: PARLEY_HOME or D:\agent\parley)
    #[arg(long, global = true)]
    parley_home: Option<PathBuf>,

    /// Explicit Windows Named Pipe name (overrides PARLEY_HOME-derived pipe)
    #[arg(long, global = true)]
    pipe: Option<String>,

    /// Run directly in-process using parley-core when the desktop app is not running
    #[arg(long, global = true)]
    standalone: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Check desktop workbench / engine health
    Health,

    /// Inspect Claude Code, Codex CLI, Antigravity binaries, auth, and proxy config
    Doctor,

    /// Show Antigravity quota and Parley local token/cache telemetry
    Usage {
        #[arg(long)]
        refresh: bool,
    },

    /// List or register git repositories
    Repos {
        #[arg(long)]
        add: Option<PathBuf>,
        #[arg(long, default_value = "")]
        name: String,
    },

    /// Delegate a coding task (or follow up in the same native session with --job)
    Delegate {
        vendor: String,
        /// Task text or '-' to read from stdin
        prompt: Option<String>,
        #[arg(long)]
        stdin: bool,
        #[arg(long)]
        file: Option<PathBuf>,
        #[arg(long)]
        verbatim_file: Option<PathBuf>,
        #[arg(long)]
        job: Option<String>,
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        #[arg(long)]
        base: Option<String>,
        #[arg(long = "allow")]
        allow: Vec<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        effort: Option<String>,
        #[arg(long)]
        timeout: Option<u64>,
        #[arg(long)]
        json: bool,
    },

    /// Parallel read-only blind consultation across vendors (e.g. codex,agy)
    Consult {
        vendors: String,
        /// Question text or '-' to read from stdin
        prompt: Option<String>,
        #[arg(long)]
        stdin: bool,
        #[arg(long)]
        file: Option<PathBuf>,
        #[arg(long)]
        verbatim_file: Option<PathBuf>,
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        #[arg(long, default_value = "")]
        files: String,
        #[arg(long)]
        timeout: Option<u64>,
        #[arg(long)]
        json: bool,
    },

    /// Cross-vendor read-only review of a delegate job
    Review {
        job_id: String,
        reviewer: String,
        #[arg(long, default_value = "")]
        instructions: String,
        #[arg(long)]
        file: Option<PathBuf>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        timeout: Option<u64>,
        #[arg(long)]
        json: bool,
    },

    /// Non-blocking status check for jobs
    Status {
        job_ids: Vec<String>,
        #[arg(long)]
        group: Option<String>,
        #[arg(long, default_value_t = 20)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },

    /// Blocking wait until jobs settle (ideal for background auto-wakeup)
    Wait {
        #[arg(long, conflicts_with = "any")]
        all: bool,
        #[arg(long, conflicts_with = "all")]
        any: bool,
        #[arg(required = true)]
        job_ids: Vec<String>,
        #[arg(long, default_value_t = 0.0)]
        timeout: f64,
        #[arg(long)]
        json: bool,
    },

    /// Tail live JSONL log of a job
    Log {
        job_id: String,
        #[arg(long, default_value_t = 80)]
        tail: usize,
    },

    /// Show diff of a job branch against base
    Diff {
        job_id: String,
        #[arg(long)]
        json: bool,
    },

    /// Preview or merge a completed delegate branch into clean main repo
    Merge {
        job_id: String,
        #[arg(long)]
        preview: bool,
        #[arg(long)]
        ff: bool,
        #[arg(long)]
        cleanup: bool,
        #[arg(long)]
        delete_branch: bool,
    },

    /// Clean up native vendor session for a finished job
    Cleanup { job_id: String },

    /// Cancel a queued or running job and kill its process tree
    Cancel { job_id: String },

    /// Resolve a safety-blocked job (discard or apply_patch)
    Unblock { job_id: String, action: String },
}

enum Backend {
    Ipc(IpcClient),
    Standalone(ParleyEngine),
}

impl Backend {
    async fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        match self {
            Backend::Ipc(client) => client.call(method, params).await.map_err(|e| {
                format!(
                    "{e}\nHint: Launch parley-desktop first, or pass --standalone for direct in-process execution."
                )
            }),
            Backend::Standalone(engine) => dispatch_standalone(engine, method, params).await,
        }
    }

    fn standalone_engine(&self) -> Option<&ParleyEngine> {
        match self {
            Backend::Standalone(engine) => Some(engine),
            Backend::Ipc(_) => None,
        }
    }

    /// Print a submit result. Over IPC the desktop runs the jobs, so the CLI can exit at once.
    /// With `--standalone` the jobs run inside this process: exiting would kill them, so block
    /// until they settle (Ctrl+C cancels them) and print the outcome.
    async fn finish_submit(
        &self,
        submitted: Value,
        job_ids: Vec<String>,
        as_json: bool,
        print_brief: impl FnOnce(&Value),
    ) -> Result<i32, String> {
        let Some(engine) = self.standalone_engine() else {
            if as_json {
                println!("{}", serde_json::to_string_pretty(&submitted).unwrap());
            } else {
                print_brief(&submitted);
            }
            return Ok(0);
        };
        if !as_json {
            print_brief(&submitted);
            eprintln!(
                "[parley] --standalone: the job runs inside this process; waiting for it to finish (Ctrl+C cancels)..."
            );
        }

        let wait_all = async {
            loop {
                let res = engine
                    .wait_for_jobs(WaitRequest {
                        job_ids: job_ids.clone(),
                        mode: WaitMode::All,
                        timeout_sec: 25.0,
                    })
                    .await
                    .map_err(|e| e.to_string())?;
                if res.done {
                    return Ok::<Vec<JobRecord>, String>(res.jobs);
                }
            }
        };

        tokio::select! {
            settled = wait_all => {
                let jobs = settled?;
                if as_json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({ "submitted": submitted, "jobs": jobs })).unwrap()
                    );
                } else {
                    for j in &jobs {
                        println!("{}\n", format_job_brief(j, true));
                    }
                }
                engine.shutdown().await;
                let failed = jobs.iter().any(|j| j.status == parley_core::JobStatus::Failed);
                Ok(if failed { 1 } else { 0 })
            }
            _ = tokio::signal::ctrl_c() => {
                for id in &job_ids {
                    let _ = engine.cancel_job(id).await;
                }
                // Give the cancelled turns time to kill their process trees and record status.
                let _ = engine
                    .wait_for_jobs(WaitRequest {
                        job_ids: job_ids.clone(),
                        mode: WaitMode::All,
                        timeout_sec: 10.0,
                    })
                    .await;
                engine.shutdown().await;
                eprintln!("[parley] cancelled");
                Ok(130)
            }
        }
    }
}

async fn dispatch_standalone(
    engine: &ParleyEngine,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    let map_err = |e: parley_core::ParleyError| e.to_string();
    let json_err = |e: serde_json::Error| e.to_string();
    match method {
        "health" => serde_json::to_value(engine.health().map_err(map_err)?).map_err(json_err),
        "doctor" => serde_json::to_value(engine.doctor().map_err(map_err)?).map_err(json_err),
        "usage" => {
            let refresh = params.get("refresh").and_then(Value::as_bool).unwrap_or(false);
            serde_json::to_value(engine.usage(refresh, None).map_err(map_err)?).map_err(json_err)
        }
        "repos.list" => Ok(json!({ "repos": engine.list_repos().map_err(map_err)? })),
        "repos.register" => {
            let path = params.get("path").and_then(Value::as_str).unwrap_or("");
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            serde_json::to_value(engine.register_repo(path, name).map_err(map_err)?)
                .map_err(json_err)
        }
        "delegate" => {
            let req: DelegateRequest = serde_json::from_value(params).map_err(json_err)?;
            serde_json::to_value(engine.submit_delegate(req).await.map_err(map_err)?)
                .map_err(json_err)
        }
        "consult" => {
            let req: ConsultRequest = serde_json::from_value(params).map_err(json_err)?;
            serde_json::to_value(engine.submit_consult(req).await.map_err(map_err)?)
                .map_err(json_err)
        }
        "review" => {
            let req: ReviewRequest = serde_json::from_value(params).map_err(json_err)?;
            serde_json::to_value(engine.submit_review(req).await.map_err(map_err)?)
                .map_err(json_err)
        }
        "wait" => {
            let req: WaitRequest = serde_json::from_value(params).map_err(json_err)?;
            serde_json::to_value(engine.wait_for_jobs(req).await.map_err(map_err)?)
                .map_err(json_err)
        }
        "jobs.list" => {
            let filter: JobFilter = serde_json::from_value(params).map_err(json_err)?;
            Ok(json!({ "jobs": engine.list_jobs(&filter).map_err(map_err)? }))
        }
        "jobs.get" => {
            let jid = params.get("job_id").and_then(Value::as_str).unwrap_or("");
            serde_json::to_value(engine.get_job_detail(jid, 60).map_err(map_err)?)
                .map_err(json_err)
        }
        "jobs.log" => {
            let jid = params.get("job_id").and_then(Value::as_str).unwrap_or("");
            let tail = params.get("tail").and_then(Value::as_u64).unwrap_or(80) as usize;
            serde_json::to_value(engine.get_job_log(jid, tail, None).map_err(map_err)?)
                .map_err(json_err)
        }
        "jobs.diff" => {
            let jid = params.get("job_id").and_then(Value::as_str).unwrap_or("");
            let fmt = params
                .get("format")
                .and_then(Value::as_str)
                .unwrap_or("structured");
            if fmt == "raw" {
                Ok(json!({ "format": "raw", "diff": engine.get_job_raw_diff(jid).map_err(map_err)? }))
            } else {
                serde_json::to_value(engine.get_job_structured_diff(jid).map_err(map_err)?)
                    .map_err(json_err)
            }
        }
        "jobs.merge_preview" => {
            let jid = params.get("job_id").and_then(Value::as_str).unwrap_or("");
            serde_json::to_value(engine.preview_merge(jid).await.map_err(map_err)?)
                .map_err(json_err)
        }
        "jobs.merge" => {
            let jid = params.get("job_id").and_then(Value::as_str).unwrap_or("");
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
            serde_json::to_value(engine.merge_job(jid, req).await.map_err(map_err)?)
                .map_err(json_err)
        }
        "jobs.cleanup" => {
            let jid = params.get("job_id").and_then(Value::as_str).unwrap_or("");
            serde_json::to_value(engine.cleanup_job_session(jid).await.map_err(map_err)?)
                .map_err(json_err)
        }
        "jobs.cancel" => {
            let jid = params.get("job_id").and_then(Value::as_str).unwrap_or("");
            let ok = engine.cancel_job(jid).await.map_err(map_err)?;
            Ok(json!({ "job_id": jid, "cancel_requested": ok }))
        }
        "jobs.unblock" => {
            let jid = params.get("job_id").and_then(Value::as_str).unwrap_or("");
            let act_str = params
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("discard");
            let act = UnblockAction::from_str(act_str).map_err(map_err)?;
            serde_json::to_value(engine.unblock_job(jid, act).await.map_err(map_err)?)
                .map_err(json_err)
        }
        other => Err(format!("Unsupported standalone method: {other}")),
    }
}

fn read_prompt_text(
    inline_arg: Option<&str>,
    file_path: Option<&Path>,
    use_stdin: bool,
) -> Result<String, String> {
    if let Some(p) = file_path {
        let raw = std::fs::read_to_string(p)
            .map_err(|_| format!("Prompt file not found or unreadable: {}", p.display()))?;
        return Ok(raw.strip_prefix('\u{feff}').unwrap_or(&raw).trim().to_string());
    }
    if use_stdin || inline_arg == Some("-") {
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .map_err(|e| format!("Failed reading stdin: {e}"))?;
        let trimmed = buf.strip_prefix('\u{feff}').unwrap_or(&buf).trim().to_string();
        if trimmed.is_empty() {
            return Err("Empty prompt received from stdin.".to_string());
        }
        return Ok(trimmed);
    }
    if let Some(arg) = inline_arg {
        if !arg.trim().is_empty() {
            return Ok(arg.trim().to_string());
        }
    }
    if !std::io::stdin().is_terminal() {
        let mut buf = String::new();
        if std::io::stdin().read_to_string(&mut buf).is_ok() {
            let trimmed = buf.strip_prefix('\u{feff}').unwrap_or(&buf).trim().to_string();
            if !trimmed.is_empty() {
                return Ok(trimmed);
            }
        }
    }
    Err("Provide prompt text via `-` / `--stdin`, `--file <path>`, or positional argument.".to_string())
}

fn read_optional_file(path: Option<&Path>) -> Result<String, String> {
    let Some(p) = path else {
        return Ok(String::new());
    };
    let raw = std::fs::read_to_string(p)
        .map_err(|e| format!("Failed reading {}: {e}", p.display()))?;
    Ok(raw.strip_prefix('\u{feff}').unwrap_or(&raw).trim().to_string())
}

fn format_job_brief(job: &JobRecord, verbose: bool) -> String {
    let mut header = format!(
        "[{}] kind={} vendor={} status={}",
        job.job_id, job.kind, job.vendor, job.status
    );
    if !job.branch_name.is_empty() {
        header.push_str(&format!(" branch={}", job.branch_name));
    }
    if job.turn_count > 0 {
        header.push_str(&format!(" turns={}", job.turn_count));
    }
    let mut lines = vec![header];

    if job.total_input_tokens > 0 || job.total_cache_read_tokens > 0 {
        lines.push(format!(
            "  tokens: in={} cache_read={} out={}",
            job.total_input_tokens, job.total_cache_read_tokens, job.total_output_tokens
        ));
    }
    if !job.blocked_reason.is_empty() {
        lines.push(format!("  BLOCKED: {}", job.blocked_reason));
        if !job.blocked_patch_path.is_empty() {
            lines.push(format!("  patch: {}", job.blocked_patch_path));
        }
    }
    if !job.error.is_empty() {
        lines.push(format!("  ERROR: {}", job.error));
    }
    for w in &job.warnings {
        lines.push(format!("  WARN: {w}"));
    }
    if let Some(code) = job.test_exit_code {
        lines.push(format!("  tests: exit_code={code}"));
    }
    if !job.diff_stat.is_empty() {
        lines.push(format!(
            "  diff_stat:\n    {}",
            job.diff_stat.replace('\n', "\n    ")
        ));
    }

    if job.kind == JobKind::Consult && verbose {
        lines.push("  --- VERBATIM OPINION ---".to_string());
        if let Some(st) = &job.structured {
            lines.push(serde_json::to_string_pretty(st).unwrap_or_default());
        } else if !job.raw_text.is_empty() {
            lines.push(job.raw_text.clone());
        }
    } else if job.kind == JobKind::Review && verbose {
        lines.push("  --- REVIEW ---".to_string());
        if let Some(st) = &job.structured {
            lines.push(serde_json::to_string_pretty(st).unwrap_or_default());
        } else if !job.raw_text.is_empty() {
            lines.push(job.raw_text.clone());
        }
    } else if !job.summary.is_empty() {
        lines.push(format!("  summary: {}", job.summary));
        if verbose {
            if let Some(qs) = job
                .structured
                .as_ref()
                .and_then(|s| s.get("questions"))
                .and_then(Value::as_array)
            {
                let items: Vec<&str> = qs.iter().filter_map(Value::as_str).collect();
                if !items.is_empty() {
                    lines.push(format!("  questions: {}", items.join("; ")));
                }
            }
            if !job.test_output.is_empty() && !matches!(job.test_exit_code, None | Some(0)) {
                let tail: String = job
                    .test_output
                    .chars()
                    .rev()
                    .take(1500)
                    .collect::<String>()
                    .chars()
                    .rev()
                    .collect();
                lines.push(format!("  test_output_tail:\n{tail}"));
            }
        }
    }

    lines.join("\n")
}

/// Normalize `-` appearing in any position for `delegate`/`consult` into `--stdin`
/// so PowerShell 5.1 piping (`"prompt" | parley delegate codex --repo . -`) always parses cleanly.
fn normalize_stdin_dash(raw: Vec<String>) -> Vec<String> {
    let mut subcmd = String::new();
    let mut i = 1;
    while i < raw.len() {
        let tok = raw[i].as_str();
        if matches!(tok, "--parley-home" | "--pipe") {
            i += 2;
            continue;
        }
        if tok.starts_with("--parley-home=")
            || tok.starts_with("--pipe=")
            || tok == "--standalone"
        {
            i += 1;
            continue;
        }
        subcmd = tok.to_string();
        break;
    }
    if subcmd != "delegate" && subcmd != "consult" {
        return raw;
    }

    let value_flags = [
        "--parley-home",
        "--pipe",
        "--file",
        "--verbatim-file",
        "--job",
        "--repo",
        "--base",
        "--allow",
        "--model",
        "--effort",
        "--timeout",
        "--files",
    ];
    let mut out = Vec::with_capacity(raw.len());
    let mut skip_next = false;
    for tok in raw {
        if skip_next {
            out.push(tok);
            skip_next = false;
            continue;
        }
        if value_flags.contains(&tok.as_str()) {
            out.push(tok);
            skip_next = true;
            continue;
        }
        if tok == "-" {
            out.push("--stdin".to_string());
        } else {
            out.push(tok);
        }
    }
    out
}

#[tokio::main]
async fn main() {
    let args_vec = normalize_stdin_dash(std::env::args().collect());
    let cli = Cli::parse_from(args_vec);
    let parley_home = cli.parley_home.unwrap_or_else(default_parley_home);

    let backend = if cli.standalone {
        let cfg = ParleyConfig::new(parley_home);
        match ParleyEngine::open(cfg) {
            Ok(eng) => Backend::Standalone(eng),
            Err(ParleyError::AlreadyRunning(detail)) => {
                eprintln!(
                    "[parley error] {detail}.\nDrop --standalone to send this command to the running desktop app."
                );
                std::process::exit(1);
            }
            Err(e) => {
                eprintln!("[parley error] Failed to initialize standalone engine: {e}");
                std::process::exit(1);
            }
        }
    } else {
        let pipe = match cli.pipe {
            Some(p) => normalize_pipe_name(&p),
            None => pipe_name_for_home(&parley_home),
        };
        Backend::Ipc(IpcClient::new(pipe))
    };

    let code = match run(cli.command, &backend).await {
        Ok(c) => c,
        Err(msg) => {
            eprintln!("[parley error] {msg}");
            1
        }
    };
    std::process::exit(code);
}

async fn run(cmd: Commands, backend: &Backend) -> Result<i32, String> {
    match cmd {
        Commands::Health => {
            let res = backend.call("health", Value::Null).await?;
            println!("{}", serde_json::to_string_pretty(&res).unwrap());
            Ok(0)
        }
        Commands::Doctor => {
            let res = backend.call("doctor", Value::Null).await?;
            println!("{}", serde_json::to_string_pretty(&res).unwrap());
            Ok(0)
        }
        Commands::Usage { refresh } => {
            let res = backend.call("usage", json!({ "refresh": refresh })).await?;
            println!("{}", serde_json::to_string_pretty(&res).unwrap());
            Ok(0)
        }
        Commands::Repos { add, name } => {
            if let Some(path) = add {
                let abs = normalize_path(&path).to_string_lossy().to_string();
                let res = backend
                    .call("repos.register", json!({ "path": abs, "name": name }))
                    .await?;
                println!("{}", serde_json::to_string_pretty(&res).unwrap());
            } else {
                let res = backend.call("repos.list", Value::Null).await?;
                println!("{}", serde_json::to_string_pretty(&res).unwrap());
            }
            Ok(0)
        }
        Commands::Delegate {
            vendor,
            prompt,
            stdin,
            file,
            verbatim_file,
            job,
            repo,
            base,
            allow,
            model,
            effort,
            timeout,
            json: as_json,
        } => {
            let v = Vendor::from_str(&vendor).map_err(|e| e.to_string())?;
            let task = read_prompt_text(prompt.as_deref(), file.as_deref(), stdin)?;
            let user_verbatim = read_optional_file(verbatim_file.as_deref())?;
            let repo_path = normalize_path(&repo).to_string_lossy().to_string();

            let req = DelegateRequest {
                vendor: v,
                repo_path,
                task,
                user_verbatim,
                job_id: job,
                base_branch: base,
                allowed_paths: allow,
                model,
                effort,
                timeout_sec: timeout,
            };
            let res = backend
                .call("delegate", serde_json::to_value(&req).unwrap())
                .await?;
            let jid = res.get("job_id").and_then(Value::as_str).unwrap_or("").to_string();
            backend
                .finish_submit(res, vec![jid], as_json, |res| {
                    let jid = res.get("job_id").and_then(Value::as_str).unwrap_or("");
                    let st = res.get("status").and_then(Value::as_str).unwrap_or("");
                    let vstr = res.get("vendor").and_then(Value::as_str).unwrap_or("");
                    let br = res.get("branch_name").and_then(Value::as_str).unwrap_or("");
                    println!("job_id={jid} status={st} vendor={vstr} branch={br}");
                })
                .await
        }
        Commands::Consult {
            vendors,
            prompt,
            stdin,
            file,
            verbatim_file,
            repo,
            files,
            timeout,
            json: as_json,
        } => {
            let question = read_prompt_text(prompt.as_deref(), file.as_deref(), stdin)?;
            let mut user_verbatim = read_optional_file(verbatim_file.as_deref())?;
            if user_verbatim.is_empty() {
                user_verbatim = question.clone();
            }
            let parsed_vendors: Vec<Vendor> = vendors
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| Vendor::from_str(s).map_err(|e| e.to_string()))
                .collect::<Result<Vec<_>, _>>()?;
            let file_list: Vec<String> = files
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect();
            let repo_path = normalize_path(&repo).to_string_lossy().to_string();

            let req = ConsultRequest {
                vendors: parsed_vendors,
                repo_path,
                question,
                user_verbatim,
                files: file_list,
                model_overrides: Default::default(),
                timeout_sec: timeout,
            };
            let res = backend
                .call("consult", serde_json::to_value(&req).unwrap())
                .await?;
            let ids: Vec<String> = res
                .get("job_ids")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
                .unwrap_or_default();
            backend
                .finish_submit(res, ids, as_json, |res| {
                    let gid = res.get("group_id").and_then(Value::as_str).unwrap_or("");
                    let ids: Vec<&str> = res
                        .get("job_ids")
                        .and_then(Value::as_array)
                        .map(|a| a.iter().filter_map(Value::as_str).collect())
                        .unwrap_or_default();
                    println!("group_id={gid} job_ids={}", ids.join(" "));
                })
                .await
        }
        Commands::Review {
            job_id,
            reviewer,
            instructions,
            file,
            model,
            timeout,
            json: as_json,
        } => {
            let rev = Vendor::from_str(&reviewer).map_err(|e| e.to_string())?;
            let inst = if file.is_some() {
                read_optional_file(file.as_deref())?
            } else {
                instructions.trim().to_string()
            };
            let req = ReviewRequest {
                target_job_id: job_id.clone(),
                reviewer: rev,
                instructions: inst,
                model,
                timeout_sec: timeout,
            };
            let res = backend
                .call("review", serde_json::to_value(&req).unwrap())
                .await?;
            let rjid = res.get("job_id").and_then(Value::as_str).unwrap_or("").to_string();
            backend
                .finish_submit(res, vec![rjid], as_json, |res| {
                    let rjid = res.get("job_id").and_then(Value::as_str).unwrap_or("");
                    let vstr = res.get("vendor").and_then(Value::as_str).unwrap_or("");
                    println!("review_job_id={rjid} reviewer={vstr} target={job_id}");
                })
                .await
        }
        Commands::Status {
            job_ids,
            group,
            limit,
            json: as_json,
        } => {
            if job_ids.len() == 1 && group.is_none() {
                let res = backend
                    .call("jobs.get", json!({ "job_id": job_ids[0], "log_tail": 60 }))
                    .await?;
                if as_json {
                    println!("{}", serde_json::to_string_pretty(&res).unwrap());
                } else {
                    let job: JobRecord = serde_json::from_value(res).map_err(|e| e.to_string())?;
                    println!("{}", format_job_brief(&job, true));
                }
                return Ok(0);
            }

            let filter = JobFilter {
                ids: if job_ids.is_empty() {
                    None
                } else {
                    Some(job_ids.clone())
                },
                group_id: group.clone(),
                limit: Some(limit),
                ..Default::default()
            };
            let res = backend
                .call("jobs.list", serde_json::to_value(&filter).unwrap())
                .await?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&res).unwrap());
            } else {
                let jobs: Vec<JobRecord> = serde_json::from_value(
                    res.get("jobs").cloned().unwrap_or_else(|| json!([])),
                )
                .map_err(|e| e.to_string())?;
                if jobs.is_empty() {
                    println!("(no jobs)");
                } else {
                    let verbose = !job_ids.is_empty() || group.is_some();
                    for j in &jobs {
                        println!("{}\n", format_job_brief(j, verbose));
                    }
                }
            }
            Ok(0)
        }
        Commands::Wait {
            all: _,
            any,
            job_ids,
            timeout,
            json: as_json,
        } => {
            let mode = if any { WaitMode::Any } else { WaitMode::All };
            let started = Instant::now();
            loop {
                let chunk = if timeout > 0.0 {
                    let rem = timeout - started.elapsed().as_secs_f64();
                    if rem <= 0.0 {
                        let req = WaitRequest {
                            job_ids: job_ids.clone(),
                            mode,
                            timeout_sec: 0.2,
                        };
                        let res = backend
                            .call("wait", serde_json::to_value(&req).unwrap())
                            .await?;
                        if as_json {
                            println!("{}", serde_json::to_string_pretty(&res).unwrap());
                        } else {
                            println!("[parley wait] Timeout reached before completion:");
                            if let Ok(jobs) = serde_json::from_value::<Vec<JobRecord>>(
                                res.get("jobs").cloned().unwrap_or_else(|| json!([])),
                            ) {
                                for j in &jobs {
                                    println!("{}", format_job_brief(j, true));
                                }
                            }
                        }
                        return Ok(2);
                    }
                    rem.clamp(0.2, 25.0)
                } else {
                    25.0
                };

                let req = WaitRequest {
                    job_ids: job_ids.clone(),
                    mode,
                    timeout_sec: chunk,
                };
                let res = backend
                    .call("wait", serde_json::to_value(&req).unwrap())
                    .await?;
                if res.get("done").and_then(Value::as_bool).unwrap_or(false) {
                    if as_json {
                        println!("{}", serde_json::to_string_pretty(&res).unwrap());
                    } else if let Ok(jobs) = serde_json::from_value::<Vec<JobRecord>>(
                        res.get("jobs").cloned().unwrap_or_else(|| json!([])),
                    ) {
                        for j in &jobs {
                            println!("{}\n", format_job_brief(j, true));
                        }
                    }
                    return Ok(0);
                }
            }
        }
        Commands::Log { job_id, tail } => {
            let res = backend
                .call("jobs.log", json!({ "job_id": job_id, "tail": tail }))
                .await?;
            if let Some(lines) = res.get("lines").and_then(Value::as_array) {
                for l in lines {
                    if let Some(s) = l.as_str() {
                        println!("{s}");
                    }
                }
            }
            Ok(0)
        }
        Commands::Diff {
            job_id,
            json: as_json,
        } => {
            if as_json {
                let res = backend
                    .call("jobs.diff", json!({ "job_id": job_id, "format": "structured" }))
                    .await?;
                println!("{}", serde_json::to_string_pretty(&res).unwrap());
            } else {
                let res = backend
                    .call("jobs.diff", json!({ "job_id": job_id, "format": "raw" }))
                    .await?;
                if let Some(s) = res.get("diff").and_then(Value::as_str) {
                    print!("{s}");
                }
            }
            Ok(0)
        }
        Commands::Merge {
            job_id,
            preview,
            ff,
            cleanup,
            delete_branch,
        } => {
            let res = if preview {
                backend
                    .call("jobs.merge_preview", json!({ "job_id": job_id }))
                    .await?
            } else {
                backend
                    .call(
                        "jobs.merge",
                        json!({
                            "job_id": job_id,
                            "no_ff": !ff,
                            "cleanup_session": cleanup,
                            "delete_branch": delete_branch
                        }),
                    )
                    .await?
            };
            println!("{}", serde_json::to_string_pretty(&res).unwrap());
            Ok(0)
        }
        Commands::Cleanup { job_id } => {
            let res = backend
                .call("jobs.cleanup", json!({ "job_id": job_id }))
                .await?;
            println!("{}", serde_json::to_string_pretty(&res).unwrap());
            Ok(0)
        }
        Commands::Cancel { job_id } => {
            let res = backend
                .call("jobs.cancel", json!({ "job_id": job_id }))
                .await?;
            println!("{}", serde_json::to_string_pretty(&res).unwrap());
            Ok(0)
        }
        Commands::Unblock { job_id, action } => {
            let _ = UnblockAction::from_str(&action).map_err(|e| e.to_string())?;
            let res = backend
                .call("jobs.unblock", json!({ "job_id": job_id, "action": action }))
                .await?;
            println!("{}", serde_json::to_string_pretty(&res).unwrap());
            Ok(0)
        }
    }
}
