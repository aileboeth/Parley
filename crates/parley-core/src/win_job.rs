//! Windows Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) managed process-tree runner
//! with wall-clock timeout, atomic cancellation, and live UTF-8 stdout streaming.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crate::error::Result;

/// Maximum time (in ms) to let stdout/stderr readers drain after child exit
/// before terminating remaining grandchildren in the Win32 Job Object.
/// Prevents losing trailing NDJSON lines to exit-vs-EOF pipe races.
pub const EXIT_STREAM_DRAIN_MS: u64 = 1_000;

/// Creation flags used for headless subprocesses on Windows:
/// `CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW` (never `DETACHED_PROCESS`).
#[cfg(windows)]
pub const WIN_SUBPROCESS_CREATION_FLAGS: u32 = 0x0000_0200 | 0x0800_0000;

#[derive(Debug, Clone)]
pub struct ProcessResult {
    pub exit_code: i32,
    pub stdout_lines: Vec<String>,
    pub stderr_text: String,
    pub timed_out: bool,
    pub cancelled: bool,
    pub duration_sec: f64,
}

#[derive(Debug, Clone)]
pub enum ProcessCommand {
    Argv(Vec<String>),
    Shell(String),
}

pub struct RunProcessOptions<'a> {
    pub cmd: ProcessCommand,
    pub cwd: &'a Path,
    pub env: &'a HashMap<String, String>,
    pub stdin_text: Option<&'a str>,
    pub timeout_sec: f64,
    pub log_path: Option<&'a Path>,
    pub cancel: Option<Arc<AtomicBool>>,
    pub on_stdout_line: Option<Arc<dyn Fn(usize, &str) + Send + Sync>>,
}

#[cfg(windows)]
mod win_impl {
    use std::mem::size_of;
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;

    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    pub struct WinJobHandle {
        handle: Option<HANDLE>,
    }

    impl WinJobHandle {
        pub fn new() -> Self {
            unsafe {
                let Ok(h) = CreateJobObjectW(None, None) else {
                    return Self { handle: None };
                };
                if h.is_invalid() {
                    return Self { handle: None };
                }
                let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
                // Intentionally omit JOB_OBJECT_LIMIT_BREAKAWAY_OK so child tools
                // (e.g., MSYS/Git Bash helpers) cannot escape the managed Job Object.
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let ok = SetInformationJobObject(
                    h,
                    JobObjectExtendedLimitInformation,
                    &info as *const _ as *const std::ffi::c_void,
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                );
                if ok.is_ok() {
                    Self { handle: Some(h) }
                } else {
                    let _ = CloseHandle(h);
                    Self { handle: None }
                }
            }
        }

        pub fn assign(&self, child: &Child) -> bool {
            let Some(h) = self.handle else {
                return false;
            };
            let proc_handle = HANDLE(child.as_raw_handle());
            unsafe { AssignProcessToJobObject(h, proc_handle).is_ok() }
        }

        pub fn terminate(&self, exit_code: u32) -> bool {
            let Some(h) = self.handle else {
                return false;
            };
            unsafe { TerminateJobObject(h, exit_code).is_ok() }
        }
    }

    impl Drop for WinJobHandle {
        fn drop(&mut self) {
            if let Some(h) = self.handle.take() {
                unsafe {
                    let _ = CloseHandle(h);
                }
            }
        }
    }
}

#[cfg(not(windows))]
mod win_impl {
    use std::process::Child;

    pub struct WinJobHandle;
    impl WinJobHandle {
        pub fn new() -> Self {
            Self
        }
        pub fn assign(&self, _child: &Child) -> bool {
            false
        }
        pub fn terminate(&self, _exit_code: u32) -> bool {
            false
        }
    }
}

use win_impl::WinJobHandle;

fn kill_tree(child: &mut Child, job: &WinJobHandle) {
    #[cfg(windows)]
    {
        if !job.terminate(1) {
            let pid = child.id().to_string();
            let mut tk = Command::new("taskkill");
            tk.args(["/PID", &pid, "/T", "/F"])
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            {
                use std::os::windows::process::CommandExt;
                tk.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
            }
            let _ = tk.status();
            let _ = child.kill();
        }
    }
    #[cfg(not(windows))]
    {
        let _ = job;
        let _ = child.kill();
    }
}

/// Spawn a subprocess inside a Win32 Job Object and stream stdout line-by-line.
pub fn run_process_in_job(opts: RunProcessOptions<'_>) -> Result<ProcessResult> {
    let started = Instant::now();

    let mut cmd = match &opts.cmd {
        ProcessCommand::Argv(argv) => {
            let Some((program, args)) = argv.split_first() else {
                return Err(crate::error::ParleyError::InvalidInput(
                    "Empty command argv".to_string(),
                ));
            };
            let mut c = Command::new(program);
            c.args(args);
            c
        }
        ProcessCommand::Shell(script) => {
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                // Hand the script to cmd.exe verbatim. `args` would quote it MSVC-style and
                // turn inner quotes into \" , which cmd does not understand
                // (`pytest -k "a or b"` broke). /S strips exactly the outer pair added here;
                // /D skips AutoRun so user cmd hooks cannot change the command's behaviour.
                let mut c = Command::new("cmd");
                c.raw_arg(format!("/D /S /C \"{script}\""));
                c
            }
            #[cfg(not(windows))]
            {
                let mut c = Command::new("sh");
                c.args(["-c", script]);
                c
            }
        }
    };

    cmd.current_dir(opts.cwd)
        .env_clear()
        .envs(opts.env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW (never DETACHED_PROCESS).
        cmd.creation_flags(WIN_SUBPROCESS_CREATION_FLAGS);
    }

    let log_file: Option<File> = if let Some(lp) = opts.log_path {
        if let Some(parent) = lp.parent() {
            std::fs::create_dir_all(parent)?;
        }
        Some(
            OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(lp)?,
        )
    } else {
        None
    };

    let job = WinJobHandle::new();
    let mut child = cmd.spawn()?;
    let _ = job.assign(&child);

    let child_stdin = child.stdin.take();
    let stdin_payload = opts.stdin_text.map(|s| s.as_bytes().to_vec());
    let t_in = thread::spawn(move || {
        if let Some(mut stdin) = child_stdin {
            if let Some(bytes) = stdin_payload {
                let _ = stdin.write_all(&bytes);
                let _ = stdin.flush();
            }
        }
    });

    let child_stdout = child.stdout.take();
    let on_line = opts.on_stdout_line.clone();
    let stdout_done = Arc::new(AtomicBool::new(false));
    let stdout_done_flag = stdout_done.clone();
    let t_out = thread::spawn(move || {
        let mut lines = Vec::new();
        let mut log_fh = log_file;
        if let Some(stdout) = child_stdout {
            let mut reader = BufReader::new(stdout);
            let mut buf = Vec::new();
            let mut line_no = 0usize;
            loop {
                buf.clear();
                match reader.read_until(b'\n', &mut buf) {
                    Ok(0) => break,
                    Ok(_) => {
                        while matches!(buf.last(), Some(b'\n' | b'\r')) {
                            buf.pop();
                        }
                        let line = String::from_utf8_lossy(&buf).into_owned();
                        line_no += 1;
                        if let Some(fh) = log_fh.as_mut() {
                            let _ = writeln!(fh, "{}", line);
                            let _ = fh.flush();
                        }
                        if let Some(cb) = &on_line {
                            cb(line_no, &line);
                        }
                        lines.push(line);
                    }
                    Err(_) => break,
                }
            }
        }
        stdout_done_flag.store(true, Ordering::SeqCst);
        lines
    });

    let child_stderr = child.stderr.take();
    let stderr_done = Arc::new(AtomicBool::new(false));
    let stderr_done_flag = stderr_done.clone();
    let t_err = thread::spawn(move || {
        let mut chunks = Vec::new();
        if let Some(stderr) = child_stderr {
            let mut reader = BufReader::new(stderr);
            let mut buf = Vec::new();
            loop {
                buf.clear();
                match reader.read_until(b'\n', &mut buf) {
                    Ok(0) => break,
                    Ok(_) => {
                        chunks.push(String::from_utf8_lossy(&buf).into_owned());
                    }
                    Err(_) => break,
                }
            }
        }
        stderr_done_flag.store(true, Ordering::SeqCst);
        chunks.concat()
    });

    let timeout = Duration::from_secs_f64(opts.timeout_sec.max(1.0));
    let mut timed_out = false;
    let mut cancelled = false;
    let mut exit_status = None;

    loop {
        if let Some(status) = child.try_wait()? {
            exit_status = Some(status);
            break;
        }
        if let Some(cancel) = &opts.cancel {
            if cancel.load(Ordering::SeqCst) {
                cancelled = true;
                break;
            }
        }
        if started.elapsed() >= timeout {
            timed_out = true;
            break;
        }
        thread::sleep(Duration::from_millis(80));
    }

    if exit_status.is_none() {
        kill_tree(&mut child, &job);
        let wait_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < wait_deadline {
            if let Ok(Some(st)) = child.try_wait() {
                exit_status = Some(st);
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        if exit_status.is_none() {
            let _ = child.kill();
            exit_status = child.wait().ok();
        }
    } else {
        // Child exited cleanly: give stdout/stderr pipes up to EXIT_STREAM_DRAIN_MS (1000ms)
        // to drain any trailing JSON lines before sweeping detached grandchildren.
        let drain_deadline = Instant::now() + Duration::from_millis(EXIT_STREAM_DRAIN_MS);
        while Instant::now() < drain_deadline
            && (!stdout_done.load(Ordering::SeqCst) || !stderr_done.load(Ordering::SeqCst))
        {
            thread::sleep(Duration::from_millis(10));
        }
    }

    // Sweep any detached grandchild processes (dev servers, watchers, etc.) and close any
    // inherited write handles so reader threads never block indefinitely.
    let _ = job.terminate(0);

    let _ = t_in.join();
    let stdout_lines = t_out.join().unwrap_or_default();
    let stderr_text = t_err.join().unwrap_or_default();

    let exit_code = exit_status.and_then(|s| s.code()).unwrap_or(-1);
    let duration_sec = (started.elapsed().as_secs_f64() * 1000.0).round() / 1000.0;

    Ok(ProcessResult {
        exit_code,
        stdout_lines,
        stderr_text,
        timed_out,
        cancelled,
        duration_sec,
    })
}
