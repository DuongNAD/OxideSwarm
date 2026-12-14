#!/usr/bin/env python3
"""Release skew check (PROTO-2, design 0076 D2).

Usage: release_skew.py RELEASE_OXIDESWARM PR_OXIDESWARM [--timeout SECONDS]
                       [--release-protocol-rs FILE] [--pr-protocol-rs FILE]
                       [--release-tag TAG]

Runs three master/worker/client pairs on loopback, each with a private temporary HOME, an
ephemeral grid port and no use of the real ~/.oxideswarm:

  1. release master, pull request worker and client
  2. pull request master, release worker and client
  3. pull request master, pull request worker and client

Each pair starts a master, one worker, then runs `workers` and `submit --command echo --wait -- hi`
with timeouts. A pair is classified as:

  works                          the task completed
  refused with the version error a peer was refused and the text names the protocol versions
  broken                         anything else

The expected verdict of each pair follows from the two binaries' protocol constants and the
one-version window (design 0083): a master accepts a peer whose version is `MIN..=CURRENT` of the
master. Both constants of each binary are read from its `crates/core/src/protocol.rs`
(`--release-protocol-rs` is `git show <tag>:crates/core/src/protocol.rs`, `--pr-protocol-rs`
defaults to the working tree's file). With them the table says what each pair should do:

  pair                                        works                    refused with the version error
  1 release master, pull request peers        PR CURRENT in rel range  otherwise (the usual case)
  2 pull request master, release peers        rel CURRENT in PR range  otherwise (window closed)
  3 pull request master and peers             always                   never

A pair whose result differs from its expected one fails the job. Without the two files nothing is
expected and the script falls back to the checks below. It also exits 1 when a pair is `broken`
(this covers a refusal that prints no version error, and a pair that speaks the same version but
does not work), or when a pair is refused although the peer's version lies inside the refuser's
supported range. The Markdown table goes to stdout and to $GITHUB_STEP_SUMMARY when that is set.

Python standard library only. Every process it starts is stopped by its own handle, never by name.
"""

import argparse
import errno
import os
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import time

WORKER_NAME = "skew-w1"
LOOPBACK = "127.0.0.1"
MAX_PROTOCOL_RS_BYTES = 2 * 1024 * 1024
MAX_LOG_READ_BYTES = 256 * 1024

WORKS = "works"
REFUSED = "refused with the version error"
BROKEN = "broken"

# `Incompatible protocol version 10 from worker (supported: 9..=9; upgrade both ...)`: the number
# after "version" is the peer's, the range is what the refusing binary supports (its own current
# version is the upper end).
VERSION_ERROR = re.compile(
    r"Incompatible protocol version (\d+) from \w+ \(supported: (\d+)\.\.=(\d+)"
)


PROTOCOL_CURRENT = re.compile(r"pub const PROTOCOL_VERSION_CURRENT: u32 = (\d+);")
PROTOCOL_MIN = re.compile(r"pub const PROTOCOL_VERSION_MIN_COMPATIBLE: u32 = (\d+);")


def parse_protocol_constants(text):
    """Returns (CURRENT, MIN_COMPATIBLE) read from the text of crates/core/src/protocol.rs."""
    current, minimum = PROTOCOL_CURRENT.search(text), PROTOCOL_MIN.search(text)
    if not (current and minimum):
        raise ValueError("PROTOCOL_VERSION_CURRENT / PROTOCOL_VERSION_MIN_COMPATIBLE not found")
    return int(current.group(1)), int(minimum.group(1))


def accepts(master, peer_version):
    """True when a master with constants `master` = (CURRENT, MIN) accepts `peer_version`."""
    current, minimum = master
    return minimum <= peer_version <= current


def expected_verdicts(release, pr):
    """The expected verdict of the three pairs for binaries with constants (CURRENT, MIN).

    A worker and client accept only an echo of their own version from the master (design 0083 D5),
    which a master of another version never gives, so a pair works exactly when the master accepts
    the peers' version.
    """
    pair1 = WORKS if accepts(release, pr[0]) else REFUSED
    pair2 = WORKS if accepts(pr, release[0]) else REFUSED
    return [pair1, pair2, WORKS]


def mismatch(verdict, want):
    """True when a pair's verdict differs from the verdict derived for it (None derives nothing)."""
    return want is not None and verdict != want


def find_version_error(*texts):
    """Returns (peer_version, min_supported, refuser_current) of the first version error, or None."""
    for text in texts:
        match = VERSION_ERROR.search(text or "")
        if match:
            return tuple(int(group) for group in match.groups())
    return None


def classify(workers_rc, workers_out, submit_rc, submit_out, worker_log):
    """Classifies one pair. Returns (verdict, ok, versions, detail).

    `ok` is False when the pair must fail the job: it is broken, or it was refused although the
    peer's version lies inside the refuser's supported range.
    `versions` is (peer_version, refuser_current) when a version error named them, else None.
    """
    if (
        submit_rc == 0
        and "completed successfully" in (submit_out or "")
        and workers_rc == 0
        and WORKER_NAME in (workers_out or "")
    ):
        return WORKS, True, None, "task completed"
    found = find_version_error(submit_out, workers_out, worker_log)
    if found:
        peer, minimum, current = found
        if minimum <= peer <= current:
            return (
                BROKEN,
                False,
                (peer, current),
                f"refused although peer version {peer} is inside the supported range "
                f"{minimum}..={current}",
            )
        return REFUSED, True, (peer, current), f"peer speaks {peer}, refuser supports {minimum}..={current}"
    return BROKEN, False, None, "neither completed nor a version error"


def _is_link_or_reparse(st):
    if stat.S_ISLNK(st.st_mode):
        return True
    if os.name == "nt":
        attrs = getattr(st, "st_file_attributes", 0)
        reparse_flag = getattr(stat, "FILE_ATTRIBUTE_REPARSE_POINT", 0x0400)
        if attrs & reparse_flag:
            return True
    return False


def _validate_regular_path(raw_path):
    raw = os.fspath(raw_path)
    if not raw or not raw.strip():
        raise ValueError("path must not be empty")
    if raw.endswith(os.sep) or (os.altsep is not None and raw.endswith(os.altsep)):
        raise ValueError(f"path must name a file, not a directory: {raw!r}")
    base = os.path.basename(raw)
    if base in ("", ".", ".."):
        raise ValueError(f"path must name a file: {raw!r}")
    abs_target = os.path.abspath(raw)
    parent = os.path.dirname(abs_target)
    probe = parent
    while probe:
        try:
            st = os.lstat(probe)
        except FileNotFoundError:
            next_probe = os.path.dirname(probe)
            if next_probe == probe:
                break
            probe = next_probe
            continue
        if _is_link_or_reparse(st):
            raise ValueError(f"refusing symlink or reparse-point ancestor directory: {probe}")
        if not stat.S_ISDIR(st.st_mode):
            raise ValueError(f"parent path component is not a directory: {probe}")
        break
    return abs_target


def _read_text_regular_bounded(path, max_bytes=MAX_PROTOCOL_RS_BYTES):
    abs_target = _validate_regular_path(path)
    st = os.lstat(abs_target)
    if _is_link_or_reparse(st):
        raise ValueError(f"refusing symlink or reparse point: {abs_target}")
    if not stat.S_ISREG(st.st_mode):
        raise ValueError(f"refusing non-regular file: {abs_target}")
    if st.st_size > max_bytes:
        raise ValueError(f"file exceeds {max_bytes} byte limit: {abs_target}")
    flags = (
        os.O_RDONLY
        | getattr(os, "O_NOFOLLOW", 0)
        | getattr(os, "O_NONBLOCK", 0)
        | getattr(os, "O_BINARY", 0)
    )
    try:
        fd = os.open(abs_target, flags)
    except OSError as exc:
        if exc.errno in (errno.ELOOP, errno.EISDIR):
            raise ValueError(f"refusing link or directory: {abs_target}") from exc
        raise
    try:
        fst = os.fstat(fd)
        if not stat.S_ISREG(fst.st_mode):
            raise ValueError(f"refusing non-regular file: {abs_target}")
        if fst.st_size > max_bytes:
            raise ValueError(f"file exceeds {max_bytes} byte limit: {abs_target}")
        chunks = []
        remaining = max_bytes + 1
        while remaining > 0:
            chunk = os.read(fd, min(65536, remaining))
            if not chunk:
                break
            chunks.append(chunk)
            remaining -= len(chunk)
        raw = b"".join(chunks)
    finally:
        os.close(fd)
    if len(raw) > max_bytes:
        raise ValueError(f"file exceeds {max_bytes} byte limit: {abs_target}")
    return raw.decode("utf-8")


def _append_summary_checked(path, content):
    abs_target = _validate_regular_path(path)
    if os.path.lexists(abs_target):
        st = os.lstat(abs_target)
        if _is_link_or_reparse(st) or not stat.S_ISREG(st.st_mode):
            raise ValueError(f"refusing symlink or non-regular summary path: {abs_target}")
    flags = (
        os.O_WRONLY
        | os.O_APPEND
        | os.O_CREAT
        | getattr(os, "O_NOFOLLOW", 0)
        | getattr(os, "O_BINARY", 0)
    )
    try:
        fd = os.open(abs_target, flags, 0o644)
    except OSError as exc:
        if exc.errno in (errno.ELOOP, errno.EISDIR):
            raise ValueError(f"refusing link or directory summary path: {abs_target}") from exc
        raise
    try:
        fst = os.fstat(fd)
        if not stat.S_ISREG(fst.st_mode):
            raise ValueError(f"refusing non-regular summary file: {abs_target}")
        with os.fdopen(fd, "wb") as f:
            fd = None
            f.write(content.encode("utf-8"))
    finally:
        if fd is not None:
            os.close(fd)


class Pair:
    """One master + worker + client run in a private directory."""

    def __init__(self, label, master_bin, worker_bin, timeout, root):
        self.label = label
        self.master_bin = master_bin
        self.worker_bin = worker_bin
        self.timeout = timeout
        self.dir = tempfile.mkdtemp(prefix="pair-", dir=root)
        self.home = os.path.join(self.dir, "home")
        os.makedirs(self.home)
        self.procs = []
        self.logs = {}

    def env(self):
        env = {k: v for k, v in os.environ.items() if not k.startswith(("RUSTY_GRID_", "OXIDESWARM_", "OXIDE_"))}
        env.update(
            HOME=self.home,
            USERPROFILE=self.home,
            OXIDESWARM_HOME=os.path.join(self.home, ".oxideswarm"),
            XDG_CONFIG_HOME=os.path.join(self.home, ".config"),
            XDG_CACHE_HOME=os.path.join(self.home, ".cache"),
            XDG_DATA_HOME=os.path.join(self.home, ".local", "share"),
            TMPDIR=self.dir,
            TEMP=self.dir,
            TMP=self.dir,
            NO_COLOR="1",
        )
        return env

    def spawn(self, name, binary, args):
        log_path = os.path.join(self.dir, name + ".log")
        self.logs[name] = log_path
        with open(log_path, "wb") as log:
            proc = subprocess.Popen(
                [binary] + args, cwd=self.dir, env=self.env(), stdout=log, stderr=subprocess.STDOUT
            )
        self.procs.append(proc)
        return proc

    def run(self, binary, args):
        try:
            done = subprocess.run(
                [binary] + args,
                cwd=self.dir,
                env=self.env(),
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                timeout=self.timeout,
            )
            return done.returncode, done.stdout.decode("utf-8", "replace")
        except subprocess.TimeoutExpired as err:
            return 124, (err.stdout or b"").decode("utf-8", "replace") + "\n[timed out]"

    def read_log(self, name):
        path = self.logs.get(name)
        if not path:
            return ""
        try:
            st = os.lstat(path)
            if _is_link_or_reparse(st) or not stat.S_ISREG(st.st_mode):
                return ""
            with open(path, "rb") as f:
                if st.st_size > MAX_LOG_READ_BYTES:
                    f.seek(st.st_size - MAX_LOG_READ_BYTES)
                return f.read(MAX_LOG_READ_BYTES).decode("utf-8", "replace")
        except OSError:
            return ""

    def stop(self):
        for proc in self.procs:
            if proc.poll() is None:
                proc.terminate()
        deadline = time.monotonic() + 5
        for proc in self.procs:
            try:
                proc.wait(timeout=max(0.1, deadline - time.monotonic()))
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()

    def execute(self):
        port_file = os.path.join(self.dir, "grid.port")
        dash_file = os.path.join(self.dir, "dashboard.port")
        master = self.spawn(
            "master",
            self.master_bin,
            [
                "master",
                "--listen", f"{LOOPBACK}:0",
                "--port-file", port_file,
                "--dashboard-port", "0",
                "--dashboard-port-file", dash_file,
            ],
        )
        port = None
        deadline = time.monotonic() + self.timeout
        while time.monotonic() < deadline and master.poll() is None:
            try:
                with open(port_file) as f:
                    port = f.read().strip()
            except OSError:
                port = None
            if port:
                break
            time.sleep(0.2)
        if not port:
            return None, "master did not start", ("", ""), (None, ""), (None, "")
        addr = f"{LOOPBACK}:{port}"
        self.spawn(
            "worker",
            self.worker_bin,
            ["worker", "--master", addr, "--no-portal", "--name", WORKER_NAME],
        )
        # Wait until the worker is listed or the worker log shows a version refusal.
        workers_rc, workers_out = None, ""
        deadline = time.monotonic() + self.timeout
        while time.monotonic() < deadline:
            workers_rc, workers_out = self.run(self.worker_bin, ["workers", "--master", addr])
            if workers_rc == 0 and WORKER_NAME in workers_out:
                break
            if find_version_error(workers_out, self.read_log("worker")):
                break
            time.sleep(0.5)
        submit_rc, submit_out = self.run(
            self.worker_bin,
            ["submit", "--master", addr, "--command", "echo", "--wait", "--", "hi"],
        )
        return addr, None, None, (workers_rc, workers_out), (submit_rc, submit_out)

    def cleanup(self):
        self.stop()
        shutil.rmtree(self.dir, ignore_errors=True)


def run_pair(label, master_bin, worker_bin, timeout, root):
    pair = Pair(label, master_bin, worker_bin, timeout, root)
    try:
        addr, error, _, (workers_rc, workers_out), (submit_rc, submit_out) = pair.execute()
        worker_log = pair.read_log("worker")
        if error:
            verdict, ok, versions, detail = BROKEN, False, None, error
        else:
            verdict, ok, versions, detail = classify(
                workers_rc, workers_out, submit_rc, submit_out, worker_log
            )
        transcript = "\n".join(
            [
                f"[master log]\n{pair.read_log('master')[-1500:]}",
                f"[worker log]\n{worker_log[-1500:]}",
                f"[workers rc={workers_rc}]\n{(workers_out or '')[-800:]}",
                f"[submit rc={submit_rc}]\n{(submit_out or '')[-800:]}",
            ]
        )
        return verdict, ok, versions, detail, transcript
    finally:
        pair.cleanup()


def _escape_table_cell(val):
    return re.sub(r"[\r\n]+", " ", str(val)).replace("|", "/")


def render_table(rows):
    """Rows are (master, worker, verdict, versions, detail[, expected])."""
    with_expected = any(len(row) > 5 for row in rows)
    header = "| Master | Worker and client | Result | Protocol versions | Detail |"
    divider = "|---|---|---|---|---|"
    if with_expected:
        header += " Expected |"
        divider += "---|"
    lines = [header, divider]
    for row in rows:
        master, worker, verdict, versions, detail = (_escape_table_cell(c) for c in row[:5])
        line = f"| {master} | {worker} | {verdict} | {versions} | {detail} |"
        if with_expected:
            expected_cell = _escape_table_cell(row[5]) if len(row) > 5 else ""
            line += f" {expected_cell} |"
        lines.append(line)
    return "\n".join(lines)


def versions_text(pair_index, versions, release_label="release"):
    """Human text for the protocol versions a pair revealed. `versions` is (peer, refuser)."""
    if not versions:
        return "same or compatible"
    peer, refuser = versions
    if pair_index == 1:  # release master refuses the PR peer
        return f"{release_label} {refuser}, pull request {peer}"
    return f"pull request {refuser}, {release_label} {peer}"


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("release_bin", help="oxideswarm binary of the newest release")
    parser.add_argument("pr_bin", help="oxideswarm binary built from the pull request")
    parser.add_argument("--timeout", type=int, default=30, help="seconds per step (default 30)")
    parser.add_argument(
        "--release-protocol-rs",
        help="crates/core/src/protocol.rs of the release (git show <tag>:crates/core/src/protocol.rs)",
    )
    parser.add_argument(
        "--pr-protocol-rs",
        default=os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "crates", "core", "src", "protocol.rs"),
        help="crates/core/src/protocol.rs of the pull request (default: this working tree)",
    )
    parser.add_argument(
        "--release-tag",
        default=None,
        help="tag of the release being tested (labels the summary heading and rows)",
    )
    args = parser.parse_args(argv)
    if args.timeout <= 0:
        print(f"error: --timeout must be a positive integer (got {args.timeout})", file=sys.stderr)
        return 2

    release_label = f"release ({args.release_tag})" if args.release_tag else "release"
    summary_heading = f"### Release skew ({args.release_tag})" if args.release_tag else "### Release skew"

    release_bin = os.path.abspath(args.release_bin)
    pr_bin = os.path.abspath(args.pr_bin)
    for path in (release_bin, pr_bin):
        if not (os.path.isfile(path) and os.access(path, os.X_OK)):
            print(f"error: {path} is not an executable file", file=sys.stderr)
            return 2

    expected = [None, None, None]
    if args.release_protocol_rs:
        try:
            release_constants = parse_protocol_constants(
                _read_text_regular_bounded(args.release_protocol_rs)
            )
            pr_constants = parse_protocol_constants(
                _read_text_regular_bounded(args.pr_protocol_rs)
            )
        except (OSError, ValueError) as err:
            print(f"error: cannot read the protocol constants: {err}", file=sys.stderr)
            return 2
        expected = expected_verdicts(release_constants, pr_constants)
        print(
            f"release protocol {release_constants[0]} (accepts {release_constants[1]}..={release_constants[0]}), "
            f"pull request protocol {pr_constants[0]} (accepts {pr_constants[1]}..={pr_constants[0]})"
        )

    plan = [
        (release_label, "pull request", release_bin, pr_bin),
        ("pull request", release_label, pr_bin, release_bin),
        ("pull request", "pull request", pr_bin, pr_bin),
    ]
    root = tempfile.mkdtemp(prefix="release-skew-")
    rows, failed, transcripts = [], [], []
    try:
        for index, (master_label, worker_label, master_bin, worker_bin) in enumerate(plan, 1):
            verdict, ok, versions, detail, transcript = run_pair(
                f"{master_label}/{worker_label}", master_bin, worker_bin, args.timeout, root
            )
            want = expected[index - 1]
            rows.append(
                (
                    master_label,
                    worker_label,
                    verdict,
                    versions_text(index, versions, release_label=release_label),
                    detail,
                    want or "not derived",
                )
            )
            if not ok:
                failed.append(f"{master_label} master with {worker_label} worker: {detail}")
                transcripts.append(f"== {master_label} master, {worker_label} worker ==\n{transcript}")
            elif mismatch(verdict, want):
                failed.append(
                    f"{master_label} master with {worker_label} worker: expected {want} from the "
                    f"protocol constants and the window, got {verdict}"
                )
                transcripts.append(f"== {master_label} master, {worker_label} worker ==\n{transcript}")
    finally:
        shutil.rmtree(root, ignore_errors=True)

    table = render_table(rows)
    print(table)
    summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary:
        try:
            _append_summary_checked(summary, f"{summary_heading}\n\n{table}\n\n")
        except (OSError, ValueError) as err:
            print(f"warning: could not write {summary}: {err}", file=sys.stderr)
    if failed:
        print("\nFAILED:", file=sys.stderr)
        for line in failed:
            print(f"- {line}", file=sys.stderr)
        for text in transcripts:
            print("\n" + text, file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
