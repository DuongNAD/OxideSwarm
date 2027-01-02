#!/usr/bin/env python3
"""Run one command for CI, show its output unchanged, and print a heartbeat line every minute.

TEST-29: `workspace tests (windows-latest)` twice lost its hosted runner at the 60-minute mark, and
no log survived to say which test was running. This wrapper:

  * runs the command with its output (stdout and stderr merged, as a CI log shows them) copied
    to this process's stdout and to `--log`, so a later step can print the tail;
  * prints `[heartbeat <UTC time> +<minutes> min] still running; last output line: <line>` every
    `--interval` seconds while the command runs;
  * after the command exits, drains the pipe for at most `--post-exit-drain` seconds (default 10 s)
    so a leftover descendant holding the pipe open cannot hang the CI step (TEST-138);
  * exits with the command's exit code.

It changes nothing about the command: same arguments, same environment, same working directory.
A CI log is never a terminal, so the command sees a pipe either way.

Usage:  python scripts/ci_heartbeat.py --log <FILE> [--interval 60] -- <command> [args...]
"""

import argparse
import datetime
import errno
import math
import os
import stat
import subprocess
import sys
import threading
import time

if os.name == "nt":
    import ctypes
    import ctypes.wintypes
    import msvcrt

    _KERNEL32 = ctypes.WinDLL("kernel32", use_last_error=True)
    _KERNEL32.PeekNamedPipe.argtypes = [
        ctypes.wintypes.HANDLE,
        ctypes.wintypes.LPVOID,
        ctypes.wintypes.DWORD,
        ctypes.POINTER(ctypes.wintypes.DWORD),
        ctypes.POINTER(ctypes.wintypes.DWORD),
        ctypes.POINTER(ctypes.wintypes.DWORD),
    ]
    _KERNEL32.PeekNamedPipe.restype = ctypes.wintypes.BOOL
    _WIN_PIPE_EOF_ERRORS = (109, 232, 233)  # ERROR_BROKEN_PIPE, ERROR_NO_DATA, ERROR_PIPE_NOT_CONNECTED
else:
    import select


def _is_link_or_reparse(st):
    if stat.S_ISLNK(st.st_mode):
        return True
    if os.name == "nt":
        attrs = getattr(st, "st_file_attributes", 0)
        reparse_flag = getattr(stat, "FILE_ATTRIBUTE_REPARSE_POINT", 0x0400)
        if attrs & reparse_flag:
            return True
    return False


def _open_log_file_checked(raw_path):
    raw = os.fspath(raw_path)
    if not raw or not raw.strip():
        raise ValueError("log path must not be empty")
    if raw.endswith(os.sep) or (os.altsep is not None and raw.endswith(os.altsep)):
        raise ValueError(f"log path must name a file, not a directory: {raw!r}")
    base = os.path.basename(raw)
    if base in ("", ".", ".."):
        raise ValueError(f"log path must name a file: {raw!r}")

    abs_target = os.path.abspath(raw)
    parent = os.path.dirname(abs_target)
    if parent:
        probe = parent
        missing = []
        while probe:
            try:
                st = os.lstat(probe)
            except FileNotFoundError:
                next_probe = os.path.dirname(probe)
                if next_probe == probe:
                    break
                missing.append(os.path.basename(probe))
                probe = next_probe
                continue
            if _is_link_or_reparse(st):
                raise ValueError(f"refusing symlink or reparse-point ancestor directory: {probe}")
            if not stat.S_ISDIR(st.st_mode):
                raise ValueError(f"parent path component is not a directory: {probe}")
            break
        cur = probe
        for part in reversed(missing):
            cur = os.path.join(cur, part)
            try:
                os.mkdir(cur)
            except FileExistsError:
                cur_st = os.lstat(cur)
                if _is_link_or_reparse(cur_st) or not stat.S_ISDIR(cur_st.st_mode):
                    raise ValueError(f"refusing non-directory or link parent: {cur}") from None

    if os.path.lexists(abs_target):
        target_st = os.lstat(abs_target)
        if _is_link_or_reparse(target_st):
            raise ValueError(f"refusing symlink or reparse-point log path: {abs_target}")
        if not stat.S_ISREG(target_st.st_mode):
            raise ValueError(f"refusing non-regular log path: {abs_target}")

    flags = (
        os.O_WRONLY
        | os.O_CREAT
        | os.O_TRUNC
        | getattr(os, "O_NOFOLLOW", 0)
        | getattr(os, "O_BINARY", 0)
    )
    try:
        fd = os.open(abs_target, flags, 0o644)
    except OSError as exc:
        if exc.errno in (errno.ELOOP, errno.EISDIR):
            raise ValueError(f"refusing link or directory log path: {abs_target}") from exc
        raise
    try:
        fst = os.fstat(fd)
        if not stat.S_ISREG(fst.st_mode):
            raise ValueError(f"refusing non-regular log file: {abs_target}")
        return os.fdopen(fd, "wb")
    except Exception:
        os.close(fd)
        raise


def _read_pipe_nonblocking(fd, wait_secs):
    """Read available bytes from pipe `fd` without ever blocking past `wait_secs`.

    Returns:
      ("data", bytes) when bytes were read,
      ("eof", b"") when all write ends of the pipe are closed,
      ("empty", b"") when no bytes arrived within `wait_secs` while the pipe stays open.
    """
    if os.name == "nt":
        handle = msvcrt.get_osfhandle(fd)
        deadline = time.monotonic() + max(0.0, wait_secs)
        while True:
            avail = ctypes.wintypes.DWORD(0)
            ok = _KERNEL32.PeekNamedPipe(handle, None, 0, None, ctypes.byref(avail), None)
            if not ok:
                err = ctypes.get_last_error()
                if err in _WIN_PIPE_EOF_ERRORS:
                    return ("eof", b"")
                raise OSError(f"PeekNamedPipe failed (Win32 error {err})")
            if avail.value > 0:
                chunk = os.read(fd, min(int(avail.value), 65536))
                return ("data", chunk) if chunk else ("eof", b"")
            remaining = deadline - time.monotonic()
            if remaining <= 0.0:
                return ("empty", b"")
            time.sleep(min(0.01, remaining))
    else:
        deadline = time.monotonic() + max(0.0, wait_secs)
        while True:
            timeout = max(0.0, deadline - time.monotonic())
            try:
                ready, _, _ = select.select([fd], [], [], timeout)
            except InterruptedError:
                continue
            if not ready:
                return ("empty", b"")
            try:
                chunk = os.read(fd, 65536)
            except InterruptedError:
                continue
            return ("data", chunk) if chunk else ("eof", b"")


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--log", required=True, help="file that receives a copy of the output")
    parser.add_argument("--interval", type=float, default=60.0, help="seconds between heartbeats")
    parser.add_argument(
        "--post-exit-drain",
        type=float,
        default=10.0,
        help="seconds to keep draining stdout after the command exits if a leftover child holds the pipe",
    )
    parser.add_argument("command", nargs=argparse.REMAINDER, help="-- <command> [args...]")
    args = parser.parse_args(argv)
    if not math.isfinite(args.interval) or args.interval <= 0.0:
        parser.error(f"--interval must be a finite positive number, got {args.interval!r}")
    if not math.isfinite(args.post_exit_drain) or args.post_exit_drain < 0.0:
        parser.error(
            f"--post-exit-drain must be a finite non-negative number, got {args.post_exit_drain!r}"
        )
    command = args.command[1:] if args.command[:1] == ["--"] else args.command
    if not command:
        parser.error("no command given (put it after --)")

    try:
        log = _open_log_file_checked(args.log)
    except ValueError as exc:
        print(f"ci_heartbeat: invalid --log path: {exc}", file=sys.stderr)
        return 2

    out = sys.stdout.buffer
    lock = threading.Lock()
    last_line = [""]
    started = time.monotonic()
    done = threading.Event()

    def heartbeat():
        while not done.wait(args.interval):
            minutes = (time.monotonic() - started) / 60.0
            now = datetime.datetime.now(datetime.timezone.utc).strftime("%H:%M:%S")
            with lock:
                line = f"[heartbeat {now} UTC +{minutes:.0f} min] still running; last output line: {last_line[0]}\n"
                out.write(line.encode("utf-8", "replace"))
                out.flush()

    with log:
        try:
            proc = subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        except OSError as e:
            print(f"ci_heartbeat: cannot start {command[0]!r}: {e}", file=sys.stderr)
            return 127

        beat = threading.Thread(target=heartbeat, daemon=True)
        beat.start()
        pending = bytearray()
        ended_with_newline = True
        exit_code = None
        exit_deadline = None
        leftover_pipe_open = False
        try:
            fd = proc.stdout.fileno() if proc.stdout is not None else None
            while fd is not None:
                if exit_code is None:
                    wait_secs = 0.05
                else:
                    wait_secs = min(0.05, max(0.0, exit_deadline - time.monotonic()))
                state, chunk = _read_pipe_nonblocking(fd, wait_secs)
                if state == "data":
                    with lock:
                        out.write(chunk)
                        out.flush()
                        log.write(chunk)
                        log.flush()
                        ended_with_newline = chunk.endswith(b"\n")
                        pending.extend(chunk)
                        while True:
                            nl = pending.find(b"\n")
                            if nl < 0:
                                if len(pending) > 4096:
                                    del pending[:-4096]
                                break
                            raw_line = bytes(pending[:nl])
                            del pending[: nl + 1]
                            text = raw_line.decode("utf-8", "replace").strip()
                            if text:
                                last_line[0] = text[:200]
                    continue
                if state == "eof":
                    break
                if exit_code is None:
                    polled = proc.poll()
                    if polled is not None:
                        exit_code = polled
                        exit_deadline = time.monotonic() + args.post_exit_drain
                elif time.monotonic() >= exit_deadline:
                    # One final immediate probe before declaring the pipe held open.
                    final_state, final_chunk = _read_pipe_nonblocking(fd, 0.0)
                    if final_state == "data":
                        with lock:
                            out.write(final_chunk)
                            out.flush()
                            log.write(final_chunk)
                            log.flush()
                            ended_with_newline = final_chunk.endswith(b"\n")
                        continue
                    if final_state == "eof":
                        break
                    leftover_pipe_open = True
                    break

            if exit_code is None:
                exit_code = proc.wait()
        finally:
            done.set()
            beat.join(timeout=2.0)
            if leftover_pipe_open:
                prefix = "" if ended_with_newline else "\n"
                warn = (
                    f"{prefix}ci_heartbeat: warning: a leftover process still holds the output pipe open "
                    f"after {args.post_exit_drain:g}s; returning command exit code {exit_code}\n"
                ).encode("utf-8", "replace")
                out.write(warn)
                out.flush()
                log.write(warn)
                log.flush()
            if proc.stdout is not None:
                try:
                    proc.stdout.close()
                except OSError:
                    pass
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=5.0)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()
    if exit_code < 0:  # killed by a signal (Unix)
        return 128 - exit_code
    return exit_code


if __name__ == "__main__":
    sys.exit(main())
