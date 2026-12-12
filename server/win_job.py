"""Windows Job Object process-tree runner with wall-clock timeout and live stdout streaming."""

from __future__ import annotations

import ctypes
import os
import signal
import subprocess
import threading
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Callable

IS_WINDOWS = os.name == "nt"


if IS_WINDOWS:
    from ctypes import wintypes

    _kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)

    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE = 0x00002000
    JobObjectExtendedLimitInformation = 9

    class _IO_COUNTERS(ctypes.Structure):
        _fields_ = [
            ("ReadOperationCount", ctypes.c_uint64),
            ("WriteOperationCount", ctypes.c_uint64),
            ("OtherOperationCount", ctypes.c_uint64),
            ("ReadTransferCount", ctypes.c_uint64),
            ("WriteTransferCount", ctypes.c_uint64),
            ("OtherTransferCount", ctypes.c_uint64),
        ]

    class _JOBOBJECT_BASIC_LIMIT_INFORMATION(ctypes.Structure):
        _fields_ = [
            ("PerProcessUserTimeLimit", ctypes.c_int64),
            ("PerJobUserTimeLimit", ctypes.c_int64),
            ("LimitFlags", wintypes.DWORD),
            ("MinimumWorkingSetSize", ctypes.c_size_t),
            ("MaximumWorkingSetSize", ctypes.c_size_t),
            ("ActiveProcessLimit", wintypes.DWORD),
            ("Affinity", ctypes.c_size_t),
            ("PriorityClass", wintypes.DWORD),
            ("SchedulingClass", wintypes.DWORD),
        ]

    class _JOBOBJECT_EXTENDED_LIMIT_INFORMATION(ctypes.Structure):
        _fields_ = [
            ("BasicLimitInformation", _JOBOBJECT_BASIC_LIMIT_INFORMATION),
            ("IoInfo", _IO_COUNTERS),
            ("ProcessMemoryLimit", ctypes.c_size_t),
            ("JobMemoryLimit", ctypes.c_size_t),
            ("PeakProcessMemoryUsed", ctypes.c_size_t),
            ("PeakJobMemoryUsed", ctypes.c_size_t),
        ]

    _kernel32.CreateJobObjectW.argtypes = [wintypes.LPVOID, wintypes.LPCWSTR]
    _kernel32.CreateJobObjectW.restype = wintypes.HANDLE
    _kernel32.SetInformationJobObject.argtypes = [
        wintypes.HANDLE,
        ctypes.c_int,
        wintypes.LPVOID,
        wintypes.DWORD,
    ]
    _kernel32.SetInformationJobObject.restype = wintypes.BOOL
    _kernel32.AssignProcessToJobObject.argtypes = [wintypes.HANDLE, wintypes.HANDLE]
    _kernel32.AssignProcessToJobObject.restype = wintypes.BOOL
    _kernel32.TerminateJobObject.argtypes = [wintypes.HANDLE, wintypes.UINT]
    _kernel32.TerminateJobObject.restype = wintypes.BOOL
    _kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
    _kernel32.CloseHandle.restype = wintypes.BOOL


class WinJobHandle:
    """Thin RAII wrapper around a Win32 Job Object (no-op on non-Windows)."""

    def __init__(self) -> None:
        self._handle: int | None = None
        if IS_WINDOWS:
            h = _kernel32.CreateJobObjectW(None, None)
            if h:
                info = _JOBOBJECT_EXTENDED_LIMIT_INFORMATION()
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
                ok = _kernel32.SetInformationJobObject(
                    h,
                    JobObjectExtendedLimitInformation,
                    ctypes.byref(info),
                    ctypes.sizeof(info),
                )
                if ok:
                    self._handle = int(h)
                else:
                    _kernel32.CloseHandle(h)

    def assign(self, proc: subprocess.Popen[bytes] | subprocess.Popen[str]) -> bool:
        if not IS_WINDOWS or self._handle is None:
            return False
        proc_handle = getattr(proc, "_handle", None)
        if not proc_handle:
            return False
        return bool(_kernel32.AssignProcessToJobObject(self._handle, int(proc_handle)))

    def terminate(self, exit_code: int = 1) -> bool:
        if not IS_WINDOWS or self._handle is None:
            return False
        return bool(_kernel32.TerminateJobObject(self._handle, exit_code))

    def close(self) -> None:
        if IS_WINDOWS and self._handle is not None:
            try:
                _kernel32.CloseHandle(self._handle)
            finally:
                self._handle = None


@dataclass(slots=True)
class ProcessResult:
    exit_code: int
    stdout_lines: list[str]
    stderr_text: str
    timed_out: bool
    duration_sec: float


def run_process_in_job(
    argv: list[str] | str,
    *,
    cwd: Path,
    env: dict[str, str],
    stdin_text: str | None = None,
    timeout_sec: float = 600.0,
    log_path: Path | None = None,
    on_stdout_line: Callable[[int, str], None] | None = None,
    cancel_event: threading.Event | None = None,
    shell: bool = False,
) -> ProcessResult:
    """Spawn a subprocess attached to a Win32 Job Object, streaming stdout live."""
    started = time.monotonic()
    stdout_lines: list[str] = []
    stderr_chunks: list[str] = []
    timed_out = False

    popen_kwargs: dict[str, object] = {}
    if IS_WINDOWS:
        popen_kwargs["creationflags"] = subprocess.CREATE_NEW_PROCESS_GROUP | getattr(
            subprocess, "CREATE_NO_WINDOW", 0
        )
    else:
        popen_kwargs["start_new_session"] = True

    log_fh = None
    if log_path is not None:
        log_path.parent.mkdir(parents=True, exist_ok=True)
        log_fh = log_path.open("w", encoding="utf-8", errors="replace", buffering=1)

    job = WinJobHandle()
    proc: subprocess.Popen[bytes] | None = None
    try:
        proc = subprocess.Popen(
            argv,
            cwd=str(cwd),
            env=env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            shell=shell,
            **popen_kwargs,  # type: ignore[arg-type]
        )
        job.assign(proc)

        def _feed_stdin() -> None:
            assert proc is not None and proc.stdin is not None
            try:
                if stdin_text is not None:
                    proc.stdin.write(stdin_text.encode("utf-8"))
                proc.stdin.flush()
            except Exception:
                pass
            finally:
                try:
                    proc.stdin.close()
                except Exception:
                    pass

        def _read_stdout() -> None:
            assert proc is not None and proc.stdout is not None
            line_no = 0
            try:
                for raw in iter(proc.stdout.readline, b""):
                    line = raw.decode("utf-8", errors="replace").rstrip("\r\n")
                    line_no += 1
                    stdout_lines.append(line)
                    if log_fh is not None:
                        try:
                            log_fh.write(line + "\n")
                            log_fh.flush()
                        except Exception:
                            pass
                    if on_stdout_line is not None:
                        try:
                            on_stdout_line(line_no, line)
                        except Exception:
                            pass
            finally:
                try:
                    proc.stdout.close()
                except Exception:
                    pass

        def _read_stderr() -> None:
            assert proc is not None and proc.stderr is not None
            try:
                for raw in iter(proc.stderr.readline, b""):
                    stderr_chunks.append(raw.decode("utf-8", errors="replace"))
            finally:
                try:
                    proc.stderr.close()
                except Exception:
                    pass

        t_in = threading.Thread(target=_feed_stdin, daemon=True)
        t_out = threading.Thread(target=_read_stdout, daemon=True)
        t_err = threading.Thread(target=_read_stderr, daemon=True)
        t_in.start()
        t_out.start()
        t_err.start()

        deadline = started + max(1.0, float(timeout_sec))
        while proc.poll() is None:
            if cancel_event is not None and cancel_event.is_set():
                timed_out = True
                break
            if time.monotonic() >= deadline:
                timed_out = True
                break
            time.sleep(0.15)

        if timed_out and proc.poll() is None:
            _kill_tree(proc, job)

        try:
            proc.wait(timeout=5.0)
        except subprocess.TimeoutExpired:
            _kill_tree(proc, job)
            try:
                proc.wait(timeout=3.0)
            except subprocess.TimeoutExpired:
                pass

        t_in.join(timeout=2.0)
        t_out.join(timeout=3.0)
        t_err.join(timeout=3.0)

        # Guarantee any detached child processes (dev servers, watchers) are swept cleanly
        job.terminate(0)

        rc = proc.returncode if proc.returncode is not None else -1
        return ProcessResult(
            exit_code=rc,
            stdout_lines=stdout_lines,
            stderr_text="".join(stderr_chunks),
            timed_out=timed_out,
            duration_sec=round(time.monotonic() - started, 3),
        )
    finally:
        if proc is not None and proc.poll() is None:
            _kill_tree(proc, job)
        job.close()
        if log_fh is not None:
            try:
                log_fh.close()
            except Exception:
                pass


def _kill_tree(proc: subprocess.Popen[bytes], job: WinJobHandle) -> None:
    if IS_WINDOWS:
        if not job.terminate(1):
            try:
                subprocess.run(
                    ["taskkill", "/PID", str(proc.pid), "/T", "/F"],
                    capture_output=True,
                    timeout=5,
                )
            except Exception:
                try:
                    proc.kill()
                except Exception:
                    pass
    else:
        try:
            os.killpg(os.getpgid(proc.pid), signal.SIGKILL)
        except Exception:
            try:
                proc.kill()
            except Exception:
                pass
