#!/usr/bin/env python3
"""Run one command for CI, show its output unchanged, and print a heartbeat line every minute.

TEST-29: `workspace tests (windows-latest)` twice lost its hosted runner at the 60-minute mark, and
no log survived to say which test was running. This wrapper:

  * runs the command with its output (stdout and stderr merged, as a CI log shows them) copied
    line by line to this process's stdout and to `--log`, so a later step can print the tail;
  * prints `[heartbeat <UTC time> +<minutes> min] still running; last output line: <line>` every
    `--interval` seconds while the command runs;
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


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--log", required=True, help="file that receives a copy of the output")
    parser.add_argument("--interval", type=float, default=60.0, help="seconds between heartbeats")
    parser.add_argument("command", nargs=argparse.REMAINDER, help="-- <command> [args...]")
    args = parser.parse_args(argv)
    if not math.isfinite(args.interval) or args.interval <= 0.0:
        parser.error(f"--interval must be a finite positive number, got {args.interval!r}")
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
        try:
            for raw in proc.stdout:
                with lock:
                    out.write(raw)
                    out.flush()
                    log.write(raw)
                    log.flush()
                    text = raw.decode("utf-8", "replace").strip()
                    if text:
                        last_line[0] = text[:200]
            code = proc.wait()
        finally:
            done.set()
            beat.join(timeout=2.0)
            if proc.stdout is not None:
                proc.stdout.close()
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=5.0)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()
    if code < 0:  # killed by a signal (Unix)
        return 128 - code
    return code


if __name__ == "__main__":
    sys.exit(main())
