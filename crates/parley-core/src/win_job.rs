//! Windows Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) managed process-tree runner
//! with wall-clock timeout, atomic cancellation, and live UTF-8 stdout streaming.

use std::collections::{HashMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crate::error::Result;

/// Maximum time (in ms) to let stdout/stderr readers drain after child exit
/// before terminating remaining grandchildren in the Win32 Job Object.
/// Prevents losing trailing NDJSON lines to exit-vs-EOF pipe races.
pub const EXIT_STREAM_DRAIN_MS: u64 = 1_000;

/// Upper bound on in-memory stdout lines retained per subprocess (log file & live callbacks
/// still receive every line; line 0 + newest tail are preserved so init & result events survive).
pub const MAX_CAPTURED_STDOUT_BYTES: usize = 32 * 1024 * 1024;

/// Upper bound on in-memory stderr retained per subprocess (keeps newest tail).
pub const MAX_CAPTURED_STDERR_BYTES: usize = 4 * 1024 * 1024;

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
    pub timed_out_idle: bool,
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
        AssignProcessToJobObject, CreateJobObjectW, JobObjectBasicAndIoAccountingInformation,
        JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
        TerminateJobObject, JOBOBJECT_BASIC_AND_IO_ACCOUNTING_INFORMATION,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    pub struct WinJobHandle {
        handle: Option<HANDLE>,
        assigned: bool,
    }

    impl WinJobHandle {
        pub fn new() -> Self {
            unsafe {
                let Ok(h) = CreateJobObjectW(None, None) else {
                    return Self {
                        handle: None,
                        assigned: false,
                    };
                };
                if h.is_invalid() {
                    return Self {
                        handle: None,
                        assigned: false,
                    };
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
                    Self {
                        handle: Some(h),
                        assigned: false,
                    }
                } else {
                    let _ = CloseHandle(h);
                    Self {
                        handle: None,
                        assigned: false,
                    }
                }
            }
        }

        pub fn assign(&mut self, child: &Child) -> bool {
            let Some(h) = self.handle else {
                return false;
            };
            let proc_handle = HANDLE(child.as_raw_handle());
            let ok = unsafe { AssignProcessToJobObject(h, proc_handle).is_ok() };
            self.assigned = ok;
            ok
        }

        #[cfg(test)]
        pub fn is_assigned(&self) -> bool {
            self.assigned
        }

        /// Returns cumulative `(total_cpu_100ns, total_rw_io_bytes)` across all processes
        /// in the Job Object (including grandchildren like `cargo`, `rustc`, `pytest`, `node`).
        pub fn accounting(&self) -> Option<(u64, u64)> {
            if !self.assigned {
                return None;
            }
            let h = self.handle?;
            let mut info = JOBOBJECT_BASIC_AND_IO_ACCOUNTING_INFORMATION::default();
            let ok = unsafe {
                QueryInformationJobObject(
                    Some(h),
                    JobObjectBasicAndIoAccountingInformation,
                    &mut info as *mut _ as *mut std::ffi::c_void,
                    size_of::<JOBOBJECT_BASIC_AND_IO_ACCOUNTING_INFORMATION>() as u32,
                    None,
                )
            };
            if ok.is_err() {
                return None;
            }
            let user_100ns = info.BasicInfo.TotalUserTime.max(0) as u64;
            let kernel_100ns = info.BasicInfo.TotalKernelTime.max(0) as u64;
            let total_cpu_100ns = user_100ns.saturating_add(kernel_100ns);
            let total_rw_io = info
                .IoInfo
                .ReadTransferCount
                .saturating_add(info.IoInfo.WriteTransferCount);
            Some((total_cpu_100ns, total_rw_io))
        }

        pub fn active_processes(&self) -> Option<u32> {
            if !self.assigned {
                return None;
            }
            let h = self.handle?;
            let mut info = JOBOBJECT_BASIC_AND_IO_ACCOUNTING_INFORMATION::default();
            let ok = unsafe {
                QueryInformationJobObject(
                    Some(h),
                    JobObjectBasicAndIoAccountingInformation,
                    &mut info as *mut _ as *mut std::ffi::c_void,
                    size_of::<JOBOBJECT_BASIC_AND_IO_ACCOUNTING_INFORMATION>() as u32,
                    None,
                )
            };
            ok.is_ok().then_some(info.BasicInfo.ActiveProcesses)
        }

        pub fn terminate(&self, exit_code: u32) -> bool {
            if !self.assigned {
                return false;
            }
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
        pub fn assign(&mut self, _child: &Child) -> bool {
            false
        }
        #[cfg(test)]
        pub fn is_assigned(&self) -> bool {
            false
        }
        pub fn accounting(&self) -> Option<(u64, u64)> {
            None
        }
        pub fn active_processes(&self) -> Option<u32> {
            None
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

fn truncate_str_tail(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut start = s.len().saturating_sub(max_bytes);
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    s[start..].to_string()
}

/// Bounded in-memory stdout line buffer that preserves the first line (e.g. `init`/`thread.started`)
/// plus the newest tail up to `max_bytes`, preventing runaway output from exhausting memory.
pub(crate) struct BoundedStdoutBuffer {
    first_line: Option<String>,
    tail: VecDeque<String>,
    total_bytes: usize,
    max_bytes: usize,
}

impl BoundedStdoutBuffer {
    pub(crate) fn new(max_bytes: usize) -> Self {
        Self {
            first_line: None,
            tail: VecDeque::new(),
            total_bytes: 0,
            max_bytes,
        }
    }

    pub(crate) fn push(&mut self, line: String) {
        let stored = if line.len() > self.max_bytes {
            truncate_str_tail(&line, self.max_bytes)
        } else {
            line
        };
        let len = stored.len();
        if self.first_line.is_none() {
            self.total_bytes = len;
            self.first_line = Some(stored);
            return;
        }
        while !self.tail.is_empty() && self.total_bytes.saturating_add(len) > self.max_bytes {
            if let Some(evicted) = self.tail.pop_front() {
                self.total_bytes = self.total_bytes.saturating_sub(evicted.len());
            }
        }
        // If even `first_line + stored` exceeds `max_bytes`, trim/replace first_line only when needed.
        if self.total_bytes.saturating_add(len) > self.max_bytes {
            let budget_for_first = self.max_bytes.saturating_sub(len);
            if let Some(first) = self.first_line.take() {
                self.total_bytes = self.total_bytes.saturating_sub(first.len());
                if budget_for_first > 0 {
                    let trimmed = truncate_str_tail(&first, budget_for_first);
                    self.total_bytes = self.total_bytes.saturating_add(trimmed.len());
                    self.first_line = Some(trimmed);
                }
            }
        }
        self.total_bytes = self.total_bytes.saturating_add(len);
        self.tail.push_back(stored);
    }

    pub(crate) fn into_vec(self) -> Vec<String> {
        let mut out = Vec::with_capacity(self.tail.len() + usize::from(self.first_line.is_some()));
        if let Some(first) = self.first_line {
            out.push(first);
        }
        out.extend(self.tail);
        out
    }
}

/// Bounded in-memory stderr buffer retaining the newest `max_bytes`.
pub(crate) struct BoundedStderrBuffer {
    chunks: VecDeque<String>,
    total_bytes: usize,
    max_bytes: usize,
}

impl BoundedStderrBuffer {
    pub(crate) fn new(max_bytes: usize) -> Self {
        Self {
            chunks: VecDeque::new(),
            total_bytes: 0,
            max_bytes,
        }
    }

    pub(crate) fn push(&mut self, chunk: String) {
        let stored = if chunk.len() > self.max_bytes {
            truncate_str_tail(&chunk, self.max_bytes)
        } else {
            chunk
        };
        let len = stored.len();
        while !self.chunks.is_empty() && self.total_bytes.saturating_add(len) > self.max_bytes {
            if let Some(evicted) = self.chunks.pop_front() {
                self.total_bytes = self.total_bytes.saturating_sub(evicted.len());
            }
        }
        self.total_bytes = self.total_bytes.saturating_add(len);
        self.chunks.push_back(stored);
    }

    pub(crate) fn into_string(self) -> String {
        let mut out = String::with_capacity(self.total_bytes);
        for c in self.chunks {
            out.push_str(&c);
        }
        out
    }
}

struct ActivityTrackingReader<R> {
    inner: R,
    started: Instant,
    last_activity_ms: Arc<AtomicU64>,
}

impl<R: Read> Read for ActivityTrackingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            let elapsed = self.started.elapsed().as_millis().min(u64::MAX as u128) as u64;
            self.last_activity_ms.fetch_max(elapsed, Ordering::Relaxed);
        }
        Ok(n)
    }
}

/// Minimum Job Object CPU time delta (100ms in 100ns units = 5% of one core over a 2s window)
/// required to count as active silent work (e.g. `cargo build` / `pytest` running silently).
/// Filters out tiny ~1ms Node/Bun idle event-loop ticks so genuinely wedged CLIs still time out.
pub(crate) const JOB_ACTIVE_CPU_THRESHOLD_100NS: u64 = 1_000_000;
/// Minimum Job Object file/pipe Read+Write transfer delta (64 KiB) per sampling window
/// required to count as active silent work.
pub(crate) const JOB_ACTIVE_IO_THRESHOLD_BYTES: u64 = 64 * 1024;

/// Work a turn may be waiting for outside its own Job Object. Software started through COM or a
/// service (e.g. an optics or CAD package driven by a script) is not a child of the CLI, so the
/// script looks silent while that program computes for an hour.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActivityWatch {
    /// Image names (`OpticStudio.exe`; case-insensitive, `.exe` optional) whose CPU use counts.
    pub process_names: Vec<String>,
    /// Files whose modification time or size changing counts.
    pub heartbeat_files: Vec<PathBuf>,
}

impl ActivityWatch {
    pub fn is_empty(&self) -> bool {
        self.process_names.is_empty() && self.heartbeat_files.is_empty()
    }
}

/// Samples an [`ActivityWatch`]; `poll` answers "did anything happen since the last poll".
pub(crate) struct ActivityProbe {
    names: Vec<String>,
    files: Vec<PathBuf>,
    /// `(pid, creation time)` -> cumulative CPU, so a reused pid never looks like progress.
    cpu: HashMap<(u32, u64), u64>,
    stamps: Vec<Option<(std::time::SystemTime, u64)>>,
}

impl ActivityProbe {
    pub(crate) fn new(watch: &ActivityWatch) -> Option<Self> {
        if watch.is_empty() {
            return None;
        }
        let names: Vec<String> = watch
            .process_names
            .iter()
            .map(|n| normalize_image_name(n))
            .filter(|n| !n.is_empty())
            .collect();
        let files = watch.heartbeat_files.clone();
        let cpu = watched_process_cpu(&names);
        let stamps = files.iter().map(|f| file_stamp(f)).collect();
        Some(Self {
            names,
            files,
            cpu,
            stamps,
        })
    }

    pub(crate) fn poll(&mut self) -> bool {
        let mut active = false;
        if !self.names.is_empty() {
            let now = watched_process_cpu(&self.names);
            let used: u64 = now
                .iter()
                .map(|(key, cpu)| cpu.saturating_sub(self.cpu.get(key).copied().unwrap_or(0)))
                .sum();
            active |= used >= JOB_ACTIVE_CPU_THRESHOLD_100NS;
            self.cpu = now;
        }
        for (file, last) in self.files.iter().zip(self.stamps.iter_mut()) {
            let now = file_stamp(file);
            if now.is_some() && now != *last {
                active = true;
            }
            *last = now;
        }
        active
    }
}

fn file_stamp(path: &Path) -> Option<(std::time::SystemTime, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

fn normalize_image_name(name: &str) -> String {
    let lower = name.trim().to_lowercase();
    if lower.is_empty() || lower.ends_with(".exe") {
        lower
    } else {
        format!("{lower}.exe")
    }
}

/// Cumulative CPU (100 ns units) of every running process whose image name is in `names`.
#[cfg(windows)]
fn watched_process_cpu(names: &[String]) -> HashMap<(u32, u64), u64> {
    use windows::Win32::Foundation::{CloseHandle, FILETIME};
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    let ticks = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
    let mut out = HashMap::new();
    if names.is_empty() {
        return out;
    }
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return out;
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut more = Process32FirstW(snap, &mut entry).is_ok();
        while more {
            let len = entry
                .szExeFile
                .iter()
                .position(|c| *c == 0)
                .unwrap_or(entry.szExeFile.len());
            let image = String::from_utf16_lossy(&entry.szExeFile[..len]).to_lowercase();
            if names.contains(&image) {
                let pid = entry.th32ProcessID;
                if let Ok(proc) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
                    let (mut created, mut exited, mut kernel, mut user) = Default::default();
                    if GetProcessTimes(proc, &mut created, &mut exited, &mut kernel, &mut user)
                        .is_ok()
                    {
                        out.insert(
                            (pid, ticks(created)),
                            ticks(kernel).saturating_add(ticks(user)),
                        );
                    }
                    let _ = CloseHandle(proc);
                }
            }
            more = Process32NextW(snap, &mut entry).is_ok();
        }
        let _ = CloseHandle(snap);
    }
    out
}

#[cfg(not(windows))]
fn watched_process_cpu(_names: &[String]) -> HashMap<(u32, u64), u64> {
    HashMap::new()
}

/// Spawn a subprocess inside a Win32 Job Object and stream stdout line-by-line.
pub fn run_process_in_job(opts: RunProcessOptions<'_>) -> Result<ProcessResult> {
    run_process_in_job_with_idle(opts, None)
}

/// [`run_process_in_job_watched`] without anything extra to watch.
pub fn run_process_in_job_with_idle(
    opts: RunProcessOptions<'_>,
    idle_timeout_sec: Option<f64>,
) -> Result<ProcessResult> {
    run_process_in_job_watched(opts, idle_timeout_sec, &ActivityWatch::default())
}

/// Spawn a subprocess inside a Win32 Job Object with optional idle (no-output) timeout
/// detection in addition to the optional wall-clock cap (`opts.timeout_sec <= 0.0` disables
/// the wall-clock cap so streaming turns can run as long as they keep producing output).
/// Activity seen by `watch` holds off the idle timeout just like output does.
pub fn run_process_in_job_watched(
    opts: RunProcessOptions<'_>,
    idle_timeout_sec: Option<f64>,
    watch: &ActivityWatch,
) -> Result<ProcessResult> {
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

    let mut job = WinJobHandle::new();
    let mut child = cmd.spawn()?;
    let _ = job.assign(&child);

    let child_stdin = child.stdin.take();
    let stdin_payload = opts.stdin_text.map(|s| s.as_bytes().to_vec());
    let stdin_done = Arc::new(AtomicBool::new(false));
    let stdin_done_flag = stdin_done.clone();
    let t_in = thread::spawn(move || {
        if let Some(mut stdin) = child_stdin {
            if let Some(bytes) = stdin_payload {
                let _ = stdin.write_all(&bytes);
                let _ = stdin.flush();
            }
        }
        stdin_done_flag.store(true, Ordering::SeqCst);
    });

    let last_activity_ms = Arc::new(AtomicU64::new(0));

    let child_stdout = child.stdout.take();
    let on_line = opts.on_stdout_line.clone();
    let stdout_done = Arc::new(AtomicBool::new(false));
    let stdout_done_flag = stdout_done.clone();
    let out_activity = last_activity_ms.clone();
    let stdout_shared = Arc::new(std::sync::Mutex::new(BoundedStdoutBuffer::new(
        MAX_CAPTURED_STDOUT_BYTES,
    )));
    let stdout_shared_bg = stdout_shared.clone();
    let t_out = thread::spawn(move || {
        let mut log_fh = log_file;
        if let Some(stdout) = child_stdout {
            let mut reader = BufReader::new(ActivityTrackingReader {
                inner: stdout,
                started,
                last_activity_ms: out_activity,
            });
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
                        if let Ok(mut guard) = stdout_shared_bg.lock() {
                            guard.push(line);
                        }
                    }
                    Err(_) => break,
                }
            }
        }
        stdout_done_flag.store(true, Ordering::SeqCst);
    });

    let child_stderr = child.stderr.take();
    let stderr_done = Arc::new(AtomicBool::new(false));
    let stderr_done_flag = stderr_done.clone();
    let err_activity = last_activity_ms.clone();
    let stderr_shared = Arc::new(std::sync::Mutex::new(BoundedStderrBuffer::new(
        MAX_CAPTURED_STDERR_BYTES,
    )));
    let stderr_shared_bg = stderr_shared.clone();
    let t_err = thread::spawn(move || {
        if let Some(stderr) = child_stderr {
            let mut reader = BufReader::new(ActivityTrackingReader {
                inner: stderr,
                started,
                last_activity_ms: err_activity,
            });
            let mut buf = Vec::new();
            loop {
                buf.clear();
                match reader.read_until(b'\n', &mut buf) {
                    Ok(0) => break,
                    Ok(_) => {
                        if let Ok(mut guard) = stderr_shared_bg.lock() {
                            guard.push(String::from_utf8_lossy(&buf).into_owned());
                        }
                    }
                    Err(_) => break,
                }
            }
        }
        stderr_done_flag.store(true, Ordering::SeqCst);
    });

    let hard_timeout = if opts.timeout_sec.is_finite() && opts.timeout_sec > 0.0 {
        Some(Duration::from_secs_f64(opts.timeout_sec))
    } else {
        None
    };
    let idle_timeout_ms = idle_timeout_sec
        .filter(|v| v.is_finite() && *v > 0.0)
        .map(|v| (v * 1000.0).round().max(1.0) as u64);
    let accounting_sample_ms = idle_timeout_ms
        .map(|ms| (ms / 3).clamp(250, 2_000))
        .unwrap_or(2_000);
    let mut last_accounting_sample_ms: u64 = 0;
    let mut prev_accounting: Option<(u64, u64)> = job.accounting();
    let mut probe = idle_timeout_ms.and_then(|_| ActivityProbe::new(watch));
    let mut timed_out = false;
    let mut timed_out_idle = false;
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
        let elapsed = started.elapsed();
        if let Some(limit) = hard_timeout {
            if elapsed >= limit {
                timed_out = true;
                timed_out_idle = false;
                break;
            }
        }
        if let Some(idle_ms) = idle_timeout_ms {
            let now_ms = elapsed.as_millis().min(u64::MAX as u128) as u64;
            // Sample Win32 Job Object CPU & disk/pipe I/O over a sliding window so long silent
            // tool commands (`cargo build`, `pytest`, `npm test`) keep the turn alive without
            // letting tiny background event-loop ticks mask a genuinely hung CLI.
            if now_ms.saturating_sub(last_accounting_sample_ms) >= accounting_sample_ms {
                last_accounting_sample_ms = now_ms;
                if let Some((cur_cpu, cur_io)) = job.accounting() {
                    if let Some((prev_cpu, prev_io)) = prev_accounting {
                        let d_cpu = cur_cpu.saturating_sub(prev_cpu);
                        let d_io = cur_io.saturating_sub(prev_io);
                        if d_cpu >= JOB_ACTIVE_CPU_THRESHOLD_100NS
                            || d_io >= JOB_ACTIVE_IO_THRESHOLD_BYTES
                        {
                            last_activity_ms.fetch_max(now_ms, Ordering::Relaxed);
                        }
                    }
                    prev_accounting = Some((cur_cpu, cur_io));
                }
                if probe.as_mut().is_some_and(ActivityProbe::poll) {
                    last_activity_ms.fetch_max(now_ms, Ordering::Relaxed);
                }
            }
            let last_ms = last_activity_ms.load(Ordering::Relaxed);
            if now_ms.saturating_sub(last_ms) >= idle_ms {
                timed_out = true;
                timed_out_idle = true;
                break;
            }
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
    let job_terminated = job.terminate(0);
    if job_terminated {
        // Wait up to 2s for kernel process teardown inside the Job Object so Windows CWD and
        // file-lock handles release cleanly before immediate worktree cleanup or retries.
        let job_drain_deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < job_drain_deadline {
            match job.active_processes() {
                None | Some(0) => break,
                Some(_) => thread::sleep(Duration::from_millis(15)),
            }
        }
    }

    // Wait boundedly for pipe threads if Job assignment failed and a detached grandchild held
    // inherited stdio handles open, preventing an indefinite join hang.
    let io_join_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < io_join_deadline
        && (!stdin_done.load(Ordering::SeqCst)
            || !stdout_done.load(Ordering::SeqCst)
            || !stderr_done.load(Ordering::SeqCst))
    {
        thread::sleep(Duration::from_millis(10));
    }

    if stdin_done.load(Ordering::SeqCst) || job_terminated {
        let _ = t_in.join();
    }
    if stdout_done.load(Ordering::SeqCst) || job_terminated {
        let _ = t_out.join();
    }
    if stderr_done.load(Ordering::SeqCst) || job_terminated {
        let _ = t_err.join();
    }

    let stdout_lines = stdout_shared
        .lock()
        .map(|mut buf| {
            std::mem::replace(&mut *buf, BoundedStdoutBuffer::new(0)).into_vec()
        })
        .unwrap_or_default();
    let stderr_text = stderr_shared
        .lock()
        .map(|mut buf| {
            std::mem::replace(&mut *buf, BoundedStderrBuffer::new(0)).into_string()
        })
        .unwrap_or_default();

    let exit_code = exit_status.and_then(|s| s.code()).unwrap_or(-1);
    let duration_sec = (started.elapsed().as_secs_f64() * 1000.0).round() / 1000.0;

    Ok(ProcessResult {
        exit_code,
        stdout_lines,
        stderr_text,
        timed_out,
        timed_out_idle,
        cancelled,
        duration_sec,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unassigned_job_handle_reports_not_assigned_and_terminate_returns_false() {
        let job = WinJobHandle::new();
        assert!(!job.is_assigned());
        assert!(
            !job.terminate(1),
            "unassigned Job Object must return false so kill_tree falls back to taskkill"
        );
    }

    #[test]
    fn bounded_stdout_buffer_preserves_first_line_and_newest_tail() {
        let mut buf = BoundedStdoutBuffer::new(30);
        buf.push("init-12345".to_string()); // 10 bytes (first_line)
        buf.push("mid-aaaaaa".to_string()); // 10 bytes
        buf.push("mid-bbbbbb".to_string()); // 10 bytes -> total 30
        buf.push("end-cccccc".to_string()); // 10 bytes -> evicts mid-aaaaaa
        buf.push("end-dddddd".to_string()); // 10 bytes -> evicts mid-bbbbbb

        let lines = buf.into_vec();
        assert_eq!(lines, vec!["init-12345", "end-cccccc", "end-dddddd"]);
    }

    #[test]
    fn bounded_buffers_handle_multibyte_utf8_truncation_safely() {
        let mut out = BoundedStdoutBuffer::new(10);
        out.push("你好世界测试数据".to_string());
        let lines = out.into_vec();
        assert_eq!(lines.len(), 1);
        assert!(lines[0].len() <= 10);

        let mut err = BoundedStderrBuffer::new(10);
        err.push("错误一".to_string());
        err.push("错误二错误三".to_string());
        let text = err.into_string();
        assert!(text.len() <= 10);
        assert!(text.ends_with("错误三"));
    }

    #[test]
    fn idle_timeout_kills_silent_process_with_timed_out_idle_flag() {
        let env: HashMap<String, String> = std::env::vars().collect();
        let cwd = std::env::temp_dir();
        #[cfg(windows)]
        let script = "ping -n 10 127.0.0.1 >nul".to_string();
        #[cfg(not(windows))]
        let script = "sleep 10".to_string();

        let res = run_process_in_job_with_idle(
            RunProcessOptions {
                cmd: ProcessCommand::Shell(script),
                cwd: &cwd,
                env: &env,
                stdin_text: None,
                timeout_sec: 0.0,
                log_path: None,
                cancel: None,
                on_stdout_line: None,
            },
            Some(0.6),
        )
        .unwrap();

        assert!(res.timed_out, "expected idle timeout to trigger");
        assert!(res.timed_out_idle, "expected timed_out_idle == true");
        assert!(
            res.duration_sec < 5.0,
            "silent process should be killed promptly, got {}s",
            res.duration_sec
        );
    }

    #[test]
    fn streaming_stdout_and_stderr_survive_past_idle_timeout_when_hard_cap_is_zero() {
        let env: HashMap<String, String> = std::env::vars().collect();
        let cwd = std::env::temp_dir();

        // 1. Streaming stdout every ~1s for ~2s with idle_timeout = 1.6s and timeout_sec = 0.0.
        #[cfg(windows)]
        let out_script =
            "echo tick1 & ping -n 2 127.0.0.1 >nul & echo tick2 & ping -n 2 127.0.0.1 >nul & echo tick3"
                .to_string();
        #[cfg(not(windows))]
        let out_script = "echo tick1; sleep 0.9; echo tick2; sleep 0.9; echo tick3".to_string();

        let res_out = run_process_in_job_with_idle(
            RunProcessOptions {
                cmd: ProcessCommand::Shell(out_script),
                cwd: &cwd,
                env: &env,
                stdin_text: None,
                timeout_sec: 0.0,
                log_path: None,
                cancel: None,
                on_stdout_line: None,
            },
            Some(1.6),
        )
        .unwrap();

        assert_eq!(res_out.exit_code, 0, "stderr: {}", res_out.stderr_text);
        assert!(!res_out.timed_out, "streaming stdout should not time out");
        assert!(!res_out.timed_out_idle);
        assert!(
            res_out.duration_sec >= 1.5,
            "expected run past idle window, got {}s",
            res_out.duration_sec
        );
        assert_eq!(res_out.stdout_lines.len(), 3);

        // 2. Streaming stderr-only also resets the idle timer.
        #[cfg(windows)]
        let err_script =
            "echo err1 1>&2 & ping -n 2 127.0.0.1 >nul & echo err2 1>&2 & ping -n 2 127.0.0.1 >nul & echo err3 1>&2"
                .to_string();
        #[cfg(not(windows))]
        let err_script =
            "echo err1 1>&2; sleep 0.9; echo err2 1>&2; sleep 0.9; echo err3 1>&2".to_string();

        let res_err = run_process_in_job_with_idle(
            RunProcessOptions {
                cmd: ProcessCommand::Shell(err_script),
                cwd: &cwd,
                env: &env,
                stdin_text: None,
                timeout_sec: 0.0,
                log_path: None,
                cancel: None,
                on_stdout_line: None,
            },
            Some(1.6),
        )
        .unwrap();

        assert_eq!(res_err.exit_code, 0);
        assert!(!res_err.timed_out, "streaming stderr should reset idle timer");
        assert!(!res_err.timed_out_idle);
        assert!(res_err.stderr_text.contains("err3"));
    }

    fn run_silent(watch: &ActivityWatch, idle: f64) -> ProcessResult {
        let env: HashMap<String, String> = std::env::vars().collect();
        run_process_in_job_watched(
            RunProcessOptions {
                cmd: ProcessCommand::Shell("ping -n 5 127.0.0.1 >nul".to_string()),
                cwd: &std::env::temp_dir(),
                env: &env,
                stdin_text: None,
                timeout_sec: 0.0,
                log_path: None,
                cancel: None,
                on_stdout_line: None,
            },
            Some(idle),
            watch,
        )
        .unwrap()
    }

    /// A script waiting for a program outside its Job Object (COM, services) used to be stopped
    /// as hung while that program was computing.
    #[cfg(windows)]
    #[test]
    fn watched_program_outside_the_job_holds_off_the_idle_timeout() {
        // A copy under its own name, so nothing else on this machine matches it.
        let dir = tempfile::tempdir().unwrap();
        let sysroot = std::env::var("SystemRoot").unwrap();
        let exe = dir.path().join("ParleyFakeSolver.exe");
        std::fs::copy(format!("{sysroot}\\System32\\cmd.exe"), &exe).unwrap();
        let mut solver = Command::new(&exe)
            .args(["/D", "/C", "for /L %i in (0,0,1) do @rem"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let watch = |name: &str| ActivityWatch {
            process_names: vec![name.to_string()],
            ..Default::default()
        };
        let watched = run_silent(&watch("parleyfakesolver"), 1.5);
        let other = run_silent(&watch("NoSuchProgram.exe"), 1.5);
        let _ = solver.kill();
        let _ = solver.wait();
        assert!(!watched.timed_out, "busy watched program must keep the turn alive");
        assert!(other.timed_out_idle, "an absent program must not");
    }

    #[test]
    fn heartbeat_file_updates_hold_off_the_idle_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let beat = dir.path().join("run.log");
        let stop = Arc::new(AtomicBool::new(false));
        let (beat_c, stop_c) = (beat.clone(), stop.clone());
        let writer = thread::spawn(move || {
            let mut n = 0usize;
            while !stop_c.load(Ordering::SeqCst) {
                n += 1;
                let _ = std::fs::write(&beat_c, "x".repeat(n));
                thread::sleep(Duration::from_millis(200));
            }
        });
        let res = run_silent(
            &ActivityWatch {
                heartbeat_files: vec![beat],
                ..Default::default()
            },
            1.5,
        );
        stop.store(true, Ordering::SeqCst);
        writer.join().unwrap();
        assert!(!res.timed_out, "a growing heartbeat file must keep the turn alive");
    }

    #[test]
    fn hard_timeout_fires_with_timed_out_idle_false_even_while_streaming() {
        let env: HashMap<String, String> = std::env::vars().collect();
        let cwd = std::env::temp_dir();
        #[cfg(windows)]
        let script = "for /L %i in (1,1,15) do @(echo tick%i & ping -n 2 127.0.0.1 >nul)".to_string();
        #[cfg(not(windows))]
        let script = "for i in $(seq 1 15); do echo tick$i; sleep 0.5; done".to_string();

        let res = run_process_in_job_with_idle(
            RunProcessOptions {
                cmd: ProcessCommand::Shell(script),
                cwd: &cwd,
                env: &env,
                stdin_text: None,
                timeout_sec: 1.0,
                log_path: None,
                cancel: None,
                on_stdout_line: None,
            },
            Some(10.0),
        )
        .unwrap();

        assert!(res.timed_out, "expected hard timeout to trigger");
        assert!(
            !res.timed_out_idle,
            "hard timeout must report timed_out_idle == false"
        );
    }

    #[cfg(windows)]
    #[test]
    fn silent_cpu_active_child_survives_past_idle_timeout() {
        let env: HashMap<String, String> = std::env::vars().collect();
        let cwd = std::env::temp_dir();
        // Zero stdout/stderr, sustained CPU burn for ~2.2s inside a Job Object with 1.1s idle timeout.
        let script = "powershell -NoProfile -Command \"$end=(Get-Date).AddSeconds(2.2); $x=0; while((Get-Date) -lt $end){ $x++ }\"".to_string();

        let res = run_process_in_job_with_idle(
            RunProcessOptions {
                cmd: ProcessCommand::Shell(script),
                cwd: &cwd,
                env: &env,
                stdin_text: None,
                timeout_sec: 0.0,
                log_path: None,
                cancel: None,
                on_stdout_line: None,
            },
            Some(1.1),
        )
        .unwrap();

        assert_eq!(res.exit_code, 0, "stderr: {}", res.stderr_text);
        assert!(
            !res.timed_out && !res.timed_out_idle,
            "silent CPU-active child (like cargo build) must not be killed by idle timeout (duration={}s)",
            res.duration_sec
        );
        assert!(
            res.duration_sec >= 1.5,
            "expected run past 1.1s idle window, got {}s",
            res.duration_sec
        );
    }
}
