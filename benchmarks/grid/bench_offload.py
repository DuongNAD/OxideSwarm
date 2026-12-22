#!/usr/bin/env python3
"""
benchmarks/grid/bench_offload.py - BENCH-4: offload against local work (design 0093 D3, design 0125 D2).

  local    arm L-mac or L-win: the two commands of W3 run on this machine
  offload  arm O: the same commands through `oxideswarm submit --workspace` on one chosen worker of a
           master that is already running
  summary  reads the record files of the three arms and prints the row of design 0125 D2 that applies

Each cycle runs one command cold (fresh target folder), warm, and after a one-line edit. The source is
a clean `git archive` of a fixed commit in a temporary folder, so the edit never touches a checkout.
Standard library only. The runbook is in benchmarks/grid/README.md.
"""

import argparse
import datetime
import getpass
import importlib.util
import io
import json
import os
import platform
import re
import secrets
import shutil
import signal
import socket
import statistics
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
from fractions import Fraction

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", ".."))
IS_WINDOWS = os.name == "nt"


def _sibling(name):
    spec = importlib.util.spec_from_file_location(name, os.path.join(HERE, name + ".py"))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


grid = _sibling("bench_grid")

COMMANDS = {
    "test": ["test", "-p", "rusty_grid_core", "--lib", "--offline"],
    "build": ["build", "--release", "--locked", "--bin", "oxideswarm"],
}
PHASES = ("cold", "warm", "edit")
ARMS = ("L-mac", "L-win", "O")
MIN_RUNS = 3

# Committed before any run (design 0093 D1 rule 1). Do not edit it after a run.
PLAN = {
    "question": "For the two commands of W3, how do the wall clock and the CPU seconds of the laptop differ "
                "between running on the laptop and offloading to the Windows machine, after a one-line edit?",
    "workload": "W3 of design 0093: `cargo test -p rusty_grid_core --lib --offline` and "
                "`cargo build --release --locked --bin oxideswarm`",
    "sizes": "cold, warm and after one edit; one uncounted warm-up cycle, then at least 3 measured cycles",
    "expected": "Written on 2026-12-23, before any run: after the edit, offload needs less than a tenth of the "
                "laptop's CPU seconds for both commands. It takes at most 0.7 of the laptop's time for the release "
                "build but not for the short test command, so the row 'Speed' is not expected.",
    "reading": "The table of design 0125 D2.",
}

ROW_SPEED = "Speed, with the record"
ROW_FREE = "Your laptop stays free, and the change is tested on three systems"
ROW_NEITHER = "Test on macOS, Windows and Linux with one call only. No speed statement"

CPU_METHOD_POSIX = (
    "os.wait4 of the command's root process: user + system time of that process and of every descendant "
    "that its parent waited for (a grandchild rustc is counted when cargo waits for it). Missed: processes "
    "that are detached, orphaned or still running when the root exits (for example a build server or a "
    "daemon), and work done for the command by processes outside its tree (indexing, antivirus, the kernel "
    "on behalf of others)."
)
CPU_METHOD_WINDOWS = (
    "Windows job object accounting (TotalUserTime + TotalKernelTime): the root process, started suspended "
    "and put into a new job, and every process created inside the job, including exited ones. Missed: "
    "processes that break away from the job or are started by a service (for example an already running "
    "mspdbsrv or antivirus), and CPU a process still running at the end uses after the root exits."
)
CPU_NOTE = (
    "Only the client process tree is counted. A master or worker on the same machine is not part of it."
)


# ---------------------------------------------------------------- measured processes

def _run_posix(argv, cwd, env, out, err, timeout):
    start = time.perf_counter()
    proc = subprocess.Popen(argv, cwd=cwd, env=env, stdin=subprocess.DEVNULL, stdout=out, stderr=err,
                            start_new_session=True)

    def kill():
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except (OSError, ProcessLookupError):
            pass

    timer = threading.Timer(timeout, kill)
    timer.start()
    try:
        _pid, status, usage = os.wait4(proc.pid, 0)
    except BaseException:
        kill()
        raise
    finally:
        timer.cancel()
    wall = time.perf_counter() - start
    proc.returncode = os.waitstatus_to_exitcode(status)
    return proc.returncode, wall, usage.ru_utime + usage.ru_stime


def _run_windows(argv, cwd, env, out, err, timeout):
    import ctypes
    from ctypes import wintypes

    class Accounting(ctypes.Structure):
        _fields_ = [
            ("TotalUserTime", ctypes.c_longlong),
            ("TotalKernelTime", ctypes.c_longlong),
            ("ThisPeriodTotalUserTime", ctypes.c_longlong),
            ("ThisPeriodTotalKernelTime", ctypes.c_longlong),
            ("TotalPageFaultCount", wintypes.DWORD),
            ("TotalProcesses", wintypes.DWORD),
            ("ActiveProcesses", wintypes.DWORD),
            ("TotalTerminatedProcesses", wintypes.DWORD),
        ]

    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    ntdll = ctypes.WinDLL("ntdll")
    kernel32.CreateJobObjectW.argtypes = [ctypes.c_void_p, wintypes.LPCWSTR]
    kernel32.CreateJobObjectW.restype = wintypes.HANDLE
    kernel32.AssignProcessToJobObject.argtypes = [wintypes.HANDLE, wintypes.HANDLE]
    kernel32.TerminateJobObject.argtypes = [wintypes.HANDLE, wintypes.UINT]
    kernel32.QueryInformationJobObject.argtypes = [
        wintypes.HANDLE, ctypes.c_int, ctypes.c_void_p, wintypes.DWORD, ctypes.c_void_p]
    kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
    ntdll.NtResumeProcess.argtypes = [wintypes.HANDLE]

    job = kernel32.CreateJobObjectW(None, None)
    if not job:
        raise ctypes.WinError(ctypes.get_last_error())
    proc = None
    try:
        create_suspended = 0x00000004
        start = time.perf_counter()
        proc = subprocess.Popen(argv, cwd=cwd, env=env, stdin=subprocess.DEVNULL, stdout=out,
                                stderr=err, creationflags=create_suspended)
        handle = int(proc._handle)
        if not kernel32.AssignProcessToJobObject(job, handle):
            raise ctypes.WinError(ctypes.get_last_error())
        if ntdll.NtResumeProcess(handle) != 0:
            raise OSError("NtResumeProcess failed")
        try:
            rc = proc.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            kernel32.TerminateJobObject(job, 1)
            rc = proc.wait()
        wall = time.perf_counter() - start
        info = Accounting()
        if not kernel32.QueryInformationJobObject(job, 1, ctypes.byref(info), ctypes.sizeof(info), None):
            raise ctypes.WinError(ctypes.get_last_error())
        return rc, wall, (info.TotalUserTime + info.TotalKernelTime) / 1e7
    except BaseException:
        kernel32.TerminateJobObject(job, 1)
        if proc is not None and proc.poll() is None:
            proc.kill()
        raise
    finally:
        kernel32.CloseHandle(job)


def run_measured(argv, cwd, env, timeout=3600):
    """Runs argv and returns exit code, wall seconds, CPU seconds of its process tree and its output."""
    with tempfile.TemporaryFile() as out, tempfile.TemporaryFile() as err:
        runner = _run_windows if IS_WINDOWS else _run_posix
        try:
            rc, wall, cpu = runner(argv, cwd, env, out, err, timeout)
        except OSError as error:
            return {"rc": 127, "wall_s": 0.0, "cpu_s": 0.0, "stdout": "", "stderr": str(error)}
        texts = []
        for stream in (out, err):
            stream.seek(0)
            texts.append(stream.read().decode("utf-8", errors="replace"))
    return {"rc": rc, "wall_s": round(wall, 4), "cpu_s": round(cpu, 4),
            "stdout": texts[0], "stderr": texts[1]}


def cpu_method():
    return CPU_METHOD_WINDOWS if IS_WINDOWS else CPU_METHOD_POSIX


# ---------------------------------------------------------------- privacy

def make_scrubber(extra=()):
    """Returns a function that removes paths, names, addresses and long hex strings from free text."""
    literals = [str(x) for x in extra if x]
    home = os.path.expanduser("~")
    literals += [home, home.replace("\\", "/"), tempfile.gettempdir(), socket.gethostname(), platform.node()]
    try:
        user = getpass.getuser()
    except Exception:
        user = ""
    literals.append(user)
    literals = sorted({x for x in literals if len(x) >= 3}, key=len, reverse=True)

    def scrub(text):
        for literal in literals:
            text = re.sub(re.escape(literal), "<redacted>", text, flags=re.IGNORECASE)
        text = re.sub(r"(?i)(/Users/|/home/|[A-Z]:\\Users\\)[^\\/\s'\"]+", r"\1<redacted>", text)
        text = re.sub(r"\b\d{1,3}(?:\.\d{1,3}){3}(?::\d+)?\b", "<address>", text)
        text = re.sub(r"\[[0-9a-fA-F:]{2,}\](?::\d+)?", "<address>", text)
        text = re.sub(r"\boxs1-[A-Za-z0-9_-]{8,}\b", "<ticket>", text)
        return re.sub(r"\b[0-9a-fA-F]{40,}\b", "<hex>", text)

    return scrub


def check_record_private(record):
    """Refuses a record that still names this machine. The plan and source commit are fixed text."""
    text = json.dumps({k: v for k, v in record.items() if k not in ("source", "harness")})
    home = os.path.expanduser("~")
    for token in (socket.gethostname(), platform.node(), home, home.replace("\\", "\\\\")):
        if len(token) >= 4 and token.lower() in text.lower():
            raise ValueError("record contains a forbidden identifier (%d characters)" % len(token))
    if re.search(r"\b(?:192\.168|10\.\d{1,3}|172\.(?:1[6-9]|2\d|3[01]))\.\d{1,3}\.\d{1,3}\b", text):
        raise ValueError("record contains a private IPv4 address")


# ---------------------------------------------------------------- source copy and edit

def export_source(repo, commit, dest):
    """`git archive <commit>` unpacked into dest. Returns the full commit id."""
    def git(*args, **kw):
        return subprocess.run(["git", "-C", repo, "-c", "core.autocrlf=false"] + list(args),
                              capture_output=True, check=True, **kw).stdout

    full = git("rev-parse", "--verify", commit + "^{commit}").decode().strip()
    data = git("archive", "--format=tar", full)
    os.makedirs(dest, exist_ok=True)
    with tarfile.open(fileobj=io.BytesIO(data)) as tar:
        # The archive comes from git; links are left out (Windows cannot create them without a right).
        members = [m for m in tar.getmembers() if m.isfile() or m.isdir()]
        kwargs = {"filter": "data"} if hasattr(tarfile, "data_filter") else {}
        tar.extractall(dest, members=members, **kwargs)
    return full


def resolve_edit_target(source, edit_file):
    """The file to edit, which must be a regular file inside the source copy."""
    root = os.path.realpath(source)
    path = os.path.realpath(os.path.join(root, edit_file))
    if os.path.isabs(edit_file) or not path.startswith(root + os.sep) or not os.path.isfile(path):
        raise ValueError("--edit-file must name a file inside the source copy: %r" % edit_file)
    return path


def apply_edit(path, nonce):
    with open(path, "ab") as f:
        f.write(("\npub const OX_BENCH4_EDIT_%d: u64 = %d;\n" % (nonce, nonce)).encode())


# ---------------------------------------------------------------- one cycle

def count_compiled(text):
    return len(re.findall(r"^\s*Compiling ", text, flags=re.MULTILINE))


def step_record(phase, result, scrub, offload):
    compiled = count_compiled(result["stdout"] + "\n" + result["stderr"])
    step = {"phase": phase, "status": "ok", "wall_s": result["wall_s"], "cpu_s": result["cpu_s"],
            "exit_code": result["rc"], "compiled_lines": compiled}
    if offload:
        step["worker_execution_time_ms"] = grid.parse_execution_time_ms(result["stdout"])
        step["workspace_sync"] = grid.parse_workspace_line(result["stderr"])
    failure = None
    if result["rc"] != 0:
        failure = "exit code %d" % result["rc"]
    elif phase == "edit" and compiled == 0:
        failure = "the edit did not recompile anything"
    elif offload and step["workspace_sync"] is None:
        failure = "no workspace sync line in the submit output"
    if failure:
        step["status"] = "failed"
        step["error"] = failure
        step["output_tail"] = scrub((result["stdout"][-600:] + "\n" + result["stderr"][-600:]).strip())
    return step


def run_cycle(execute, source, edit_path, nonce, scrub, offload):
    """cold, warm, edit. After a failed step the rest are recorded as skipped."""
    with open(edit_path, "rb") as f:
        original = f.read()
    steps, failed = [], False
    try:
        for phase in PHASES:
            if failed:
                steps.append({"phase": phase, "status": "skipped"})
                continue
            if phase == "edit":
                apply_edit(edit_path, nonce)
            step = step_record(phase, execute(), scrub, offload)
            steps.append(step)
            failed = step["status"] != "ok"
    finally:
        with open(edit_path, "wb") as f:
            f.write(original)
    return steps


# ---------------------------------------------------------------- machine facts

def machine_facts():
    power = grid.power_state()
    if isinstance(power, list):
        power = power[0] if power else "unknown"
    if IS_WINDOWS:
        status = grid.sh(["powershell", "-NoProfile", "-Command",
                          "(Get-CimInstance Win32_Battery).BatteryStatus"])
        power = "battery status %s" % status if status else "no battery found"
    return {"hardware": grid.hardware(), "os": grid.os_info(), "power": power}


def tool_version(tool):
    return grid.sh([tool, "-V"]) or "unknown"


# ---------------------------------------------------------------- offload preflight

def describe_worker(listing, name):
    """Checks that exactly one connected worker has `name`, workspaces and cargo; returns its facts."""
    matches = [w for w in listing if isinstance(w, dict) and w.get("name") == name
               and "state:disconnected" not in (w.get("tags") or [])]
    if len(matches) != 1:
        raise RuntimeError("expected exactly one connected worker with the chosen name, found %d" % len(matches))
    tags = [str(t) for t in matches[0].get("tags") or []]
    for needed, hint in (("feat:workspaces", "start it with --workspaces"),
                         ("tool:cargo", "put cargo on its PATH")):
        if needed not in tags:
            raise RuntimeError("the chosen worker lacks the tag %s (%s)" % (needed, hint))
    tag = lambda key: next((t[len(key) + 1:] for t in tags if t.startswith(key + ":")), None)
    return {"os": tag("os"), "arch": tag("arch"), "cpu_cores": matches[0].get("cpu_cores"),
            "ram_mb": matches[0].get("ram_mb"), "slots": tag("slots"), "isolation": tag("iso"),
            "link": tag("link"), "protocol": tag("proto")}


class Offload:
    """Client commands against the running master, under a private HOME. The secret is never read."""

    def __init__(self, args, tmp):
        self.binary = os.path.abspath(args.bin)
        self.master = args.master
        self.worker = args.worker
        self.secret_file = os.path.abspath(args.secret_file)
        config = os.path.join(tmp, "empty.toml")
        open(config, "w").close()
        env = grid._client_env(os.path.join(tmp, "home-client"), config)
        env.pop("OXIDESWARM_SECRET", None)
        self.env = env

    def command(self, sub, extra):
        return [self.binary, sub, "--master", self.master, "--secret-file", self.secret_file] + extra

    def submit(self, extra, cargo_args, jobs, cwd, as_json=False, timeout=3600):
        options = ["--worker", self.worker, "--timeout-secs", str(timeout), "--wait"] + extra
        if as_json:
            options.append("--json")
        options += ["--env", "CARGO_TERM_COLOR=never"]
        if jobs:
            options += ["--env", "CARGO_BUILD_JOBS=%d" % jobs]
        return run_measured(self.command("submit", options + ["--"] + cargo_args), cwd, self.env, timeout + 120)

    def workers(self):
        result = run_measured(self.command("workers", ["--json"]), None, self.env, 120)
        if result["rc"] != 0:
            raise RuntimeError("workers --json failed: %s" % result["stderr"][-600:])
        return json.loads(result["stdout"])

    def tool_version(self, tool, jobs, cwd):
        result = self.submit([], [tool, "-V"], jobs, cwd, as_json=True, timeout=120)
        try:
            return str(json.loads(result["stdout"]).get("stdout") or "unknown").strip()
        except (ValueError, AttributeError):
            return "unknown"


# ---------------------------------------------------------------- arms

def run_arm(args):
    offload = args.mode == "offload"
    arm = "O" if offload else args.arm or {"Darwin": "L-mac", "Windows": "L-win"}.get(platform.system())
    if arm is None:
        raise SystemExit("--arm L-mac or L-win is required on this system")
    names = args.commands
    started = datetime.datetime.now(datetime.timezone.utc)
    tmp = tempfile.mkdtemp(prefix="oxoffload-")
    scrub = make_scrubber([tmp, os.path.realpath(tmp)] + (
        [args.master, args.master.rsplit(":", 1)[0], args.worker, os.path.abspath(args.secret_file)]
        if offload else []))
    record = {
        "benchmark": "bench-4-offload",
        "arm": arm,
        "rehearsal": args.rehearsal,
        "plan": PLAN,
        "date_utc": started.strftime("%Y-%m-%dT%H:%M:%SZ"),
        "harness": grid.git_info(),
        "parameters": {"runs": args.runs, "warmups": args.warmups, "jobs": args.jobs,
                       "edit_file": args.edit_file, "commands": {n: COMMANDS[n] for n in names}},
        "machine": machine_facts(),
        "cpu_measurement": {"method": cpu_method(), "scope": CPU_NOTE},
        "load_average_before": grid.load_avg(),
        "warmup": [],
        "runs": [],
        "status": "ok",
    }
    try:
        source = os.path.join(tmp, "src")
        record["source"] = {"commit": export_source(os.path.abspath(args.repo), args.commit, source)}
        edit_path = resolve_edit_target(source, args.edit_file)
        run_id = secrets.token_hex(3)

        if offload:
            client = Offload(args, tmp)
            version = run_measured([client.binary, "--version"], tmp, client.env, 60)["stdout"].strip()
            record["binary"] = {"version": scrub(version),
                                "build_profile": grid.build_profile(client.binary)}
            record["worker"] = describe_worker(client.workers(), args.worker)
            record["toolchain"] = {t: scrub(client.tool_version(t, args.jobs, tmp)) for t in ("cargo", "rustc")}
            # W3 is offline for `cargo test`: fill the worker's cargo cache before anything is timed.
            fetch = client.submit(["--workspace", "bench4-fetch-%s" % run_id], ["cargo", "fetch", "--locked"],
                                  args.jobs, source)
            if fetch["rc"] != 0:
                raise RuntimeError("cargo fetch on the worker failed: %s" % (fetch["stdout"] + fetch["stderr"])[-600:])
        else:
            record["toolchain"] = {"cargo": scrub(tool_version(args.cargo)), "rustc": scrub(tool_version("rustc"))}
            env = dict(os.environ, CARGO_TERM_COLOR="never", RUSTC_WRAPPER="")
            env.pop("CARGO_TARGET_DIR", None)
            if args.jobs:
                env["CARGO_BUILD_JOBS"] = str(args.jobs)
            fetch = run_measured([args.cargo, "fetch", "--locked"], source, env)
            if fetch["rc"] != 0:
                raise RuntimeError("cargo fetch failed: %s" % fetch["stderr"][-600:])

        for cycle in range(args.warmups + args.runs):
            counted = cycle >= args.warmups
            for name in names:
                print("[%s] %s cycle %d/%d%s: %s" % (
                    arm, "measured" if counted else "warm-up", cycle + 1, args.warmups + args.runs,
                    " (rehearsal)" if args.rehearsal else "", name), flush=True)
                if offload:
                    workspace = "bench4-%s-%s-%d" % (name, run_id, cycle)

                    def execute(name=name, workspace=workspace):
                        return client.submit(["--workspace", workspace, "--require-tool", "cargo"],
                                             ["cargo"] + COMMANDS[name], args.jobs, source)
                else:
                    target = os.path.join(tmp, "target-%s-%d" % (name, cycle))

                    def execute(name=name, target=target):
                        return run_measured([args.cargo] + COMMANDS[name], source,
                                            dict(env, CARGO_TARGET_DIR=target))
                steps = run_cycle(execute, source, edit_path, secrets.randbelow(10 ** 12), scrub, offload)
                if not offload:
                    shutil.rmtree(target, ignore_errors=True)
                record["runs" if counted else "warmup"].append(
                    {"command": name, "cycle": cycle + 1, "steps": steps})
                for step in steps:
                    if step["status"] == "failed":
                        print("  %s FAILED: %s\n%s" % (step["phase"], step["error"], step["output_tail"]), flush=True)
                        record["status"] = "failed"
                    elif step["status"] == "ok":
                        print("  %-4s wall %.2f s, client CPU %.2f s" % (
                            step["phase"], step["wall_s"], step["cpu_s"]), flush=True)
    except (Exception, KeyboardInterrupt) as error:
        record["status"] = "failed"
        detail = getattr(error, "stderr", None)
        detail = detail.decode("utf-8", errors="replace")[-600:] if isinstance(detail, bytes) else ""
        record["failure"] = scrub("%s: %s %s" % (type(error).__name__, error, detail)).strip()
        print("arm %s FAILED: %s" % (arm, record["failure"]), flush=True)
    finally:
        shutil.rmtree(tmp, ignore_errors=True)
    record["load_average_after"] = grid.load_avg()
    record["summary"] = summarize_record(record)
    check_record_private(record)
    return record


def summarize_record(record):
    """Median, range and run count per command and phase over the measured cycles that succeeded."""
    out = {}
    for name in record["parameters"]["commands"]:
        for phase in PHASES:
            steps = [s for run in record["runs"] if run["command"] == name
                     for s in run["steps"] if s["phase"] == phase]
            ok = [s for s in steps if s["status"] == "ok"]
            row = {"ok": len(ok), "not_ok": len(steps) - len(ok)}
            if ok:
                row["wall_s"] = grid.summarize([s["wall_s"] for s in ok])
                row["cpu_s"] = grid.summarize([s["cpu_s"] for s in ok])
            out.setdefault(name, {})[phase] = row
    return out


def result_path(directory, record):
    os_name = {"darwin": "macos"}.get(record["machine"]["os"]["system"].lower(),
                                      record["machine"]["os"]["system"].lower())
    base = "%s-bench4-%s-%s-%s" % (record["date_utc"][:10], record["arm"].lower(), os_name,
                                   record["machine"]["os"]["machine"].lower())
    path, n = os.path.join(directory, base + ".json"), 1
    while os.path.exists(path):
        n += 1
        path = os.path.join(directory, "%s-%d.json" % (base, n))
    return path


# ---------------------------------------------------------------- summary (design 0125 D2)

def at_most(value, factor, base):
    """value <= factor * base, in exact decimal arithmetic so the borders are inclusive."""
    return Fraction(str(value)) <= Fraction(factor) * Fraction(str(base))


def edit_medians(record, name):
    """(wall, cpu) medians after the edit, computed from the raw steps; None if the arm is not complete."""
    runs = [r for r in record.get("runs", []) if r.get("command") == name]
    steps = [s for r in runs for s in r["steps"] if s["phase"] == "edit"]
    if len(steps) < MIN_RUNS or any(s["status"] != "ok" for r in runs for s in r["steps"]):
        return None
    return (statistics.median([s["wall_s"] for s in steps]),
            statistics.median([s["cpu_s"] for s in steps]))


def decide(records):
    """(row or None, reasons for incomplete, numbers per command)."""
    reasons, by_arm = [], {}
    for record in records:
        if record.get("benchmark") != "bench-4-offload" or record.get("arm") not in ARMS:
            reasons.append("a file is not a BENCH-4 record")
        elif record["arm"] in by_arm:
            reasons.append("more than one record for arm %s" % record["arm"])
        else:
            by_arm[record["arm"]] = record
    for arm in ARMS:
        if arm not in by_arm:
            reasons.append("arm %s is missing" % arm)
    for arm, record in by_arm.items():
        if record.get("rehearsal"):
            reasons.append("arm %s is a rehearsal" % arm)
        if record.get("status") != "ok":
            reasons.append("arm %s is recorded as failed" % arm)
    for what, key, arms in (("source commit", lambda r: (r.get("source") or {}).get("commit"), ARMS),
                            ("edited file", lambda r: r.get("parameters", {}).get("edit_file"), ARMS),
                            ("job limit", lambda r: r.get("parameters", {}).get("jobs"), ("L-mac", "O"))):
        if len({key(by_arm[a]) for a in arms if a in by_arm}) > 1:
            reasons.append("the arms differ in %s" % what)
    numbers = {}
    for name in COMMANDS:
        for arm, record in by_arm.items():
            medians = edit_medians(record, name)
            if medians is None:
                reasons.append("arm %s has fewer than %d clean cycles of `%s`" % (arm, MIN_RUNS, name))
            else:
                numbers.setdefault(name, {})[arm] = {"wall_s": medians[0], "cpu_s": medians[1]}
    if reasons:
        return None, reasons, numbers
    speed = all(at_most(numbers[n]["O"]["wall_s"], "0.7", numbers[n]["L-mac"]["wall_s"]) for n in COMMANDS)
    free = all(at_most(numbers[n]["O"]["cpu_s"], "0.1", numbers[n]["L-mac"]["cpu_s"]) for n in COMMANDS)
    return ROW_SPEED if speed else ROW_FREE if free else ROW_NEITHER, [], numbers


def format_summary(records):
    row, reasons, numbers = decide(records)
    lines = []
    for record in sorted(records, key=lambda r: str(r.get("arm"))):
        lines.append("Arm %s (%s)%s" % (record.get("arm"), record.get("status"),
                                        ", REHEARSAL" if record.get("rehearsal") else ""))
        for name, phases in record.get("summary", {}).items():
            for phase, data in phases.items():
                if "wall_s" in data:
                    lines.append("  %-5s %-4s wall %9.2f s  client CPU %9.2f s  (%d ok, %d not ok)" % (
                        name, phase, data["wall_s"]["median"], data["cpu_s"]["median"], data["ok"], data["not_ok"]))
                else:
                    lines.append("  %-5s %-4s no successful run (%d not ok)" % (name, phase, data["not_ok"]))
    lines.append("")
    lines.append("After a one-line edit, offload (O) against the laptop (L-mac):")
    for name, arms in numbers.items():
        if "O" in arms and "L-mac" in arms:
            o, mac = arms["O"], arms["L-mac"]
            ratio = lambda a, b: "%.3f" % (a / b) if b else "n/a"
            lines.append("  %-5s wall %.2f / %.2f = %s (limit 0.7); CPU %.2f / %.2f = %s (limit 0.1)" % (
                name, o["wall_s"], mac["wall_s"], ratio(o["wall_s"], mac["wall_s"]),
                o["cpu_s"], mac["cpu_s"], ratio(o["cpu_s"], mac["cpu_s"])))
    if row is None:
        lines.append("Verdict: incomplete, no row of design 0125 D2 is chosen.")
        lines += ["  - " + reason for reason in reasons]
    else:
        lines.append("Row of design 0125 D2: %s" % row)
    return "\n".join(lines)


# ---------------------------------------------------------------- main

def parse_args(argv=None):
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="mode", required=True)
    local = sub.add_parser("local", help="arm L-mac or L-win on this machine")
    local.add_argument("--arm", choices=("L-mac", "L-win"), help="default: from the operating system")
    local.add_argument("--cargo", default="cargo", help="cargo executable (default: cargo)")
    off = sub.add_parser("offload", help="arm O through a running master")
    off.add_argument("--master", required=True, help="address of the running master, <HOST:PORT>")
    off.add_argument("--worker", required=True, help="name of the worker that runs the commands")
    off.add_argument("--secret-file", required=True, help="cluster secret file of that master")
    default_bin = os.path.join(REPO, "target", "release", "oxideswarm" + (".exe" if IS_WINDOWS else ""))
    off.add_argument("--bin", default=default_bin, help="oxideswarm binary of the client")
    for parser in (local, off):
        parser.add_argument("--repo", default=REPO, help="git checkout to take the source from")
        parser.add_argument("--commit", default="HEAD", help="commit to measure (default: HEAD)")
        parser.add_argument("--runs", type=int, default=3, help="measured cycles per command (default 3)")
        parser.add_argument("--warmups", type=int, default=1, help="uncounted cycles first (default 1)")
        parser.add_argument("--commands", nargs="+", choices=tuple(COMMANDS), default=list(COMMANDS),
                            help="commands of W3 (default: both)")
        parser.add_argument("--jobs", type=int, help="CARGO_BUILD_JOBS for the commands (default: cargo's)")
        parser.add_argument("--edit-file", default="crates/core/src/lib.rs",
                            help="file of the source copy that gets the one-line edit")
        parser.add_argument("--rehearsal", action="store_true", help="mark the record as not a result")
        parser.add_argument("--out", help="record file (default: benchmarks/grid/results/...)")
        parser.add_argument("--no-write", action="store_true", help="print the record instead of writing it")
    summary = sub.add_parser("summary", help="choose the row of design 0125 D2 from record files")
    summary.add_argument("records", nargs="+", help="record files of the arms L-mac, L-win and O")
    args = ap.parse_args(argv)
    if args.mode != "summary" and (args.runs < 1 or args.warmups < 0):
        ap.error("--runs must be at least 1 and --warmups at least 0")
    return args


def main(argv=None):
    args = parse_args(argv)
    if args.mode == "summary":
        records = []
        for path in args.records:
            with open(path, encoding="utf-8") as f:
                records.append(json.load(f))
        print(format_summary(records))
        return 0
    record = run_arm(args)
    text = json.dumps(record, indent=2)
    if args.no_write:
        print(text)
    else:
        out = args.out or result_path(os.path.join(HERE, "results"), record)
        grid.write_result_atomic(out, text + "\n")
        print("wrote", out)
    return 0 if record["status"] == "ok" else 1


if __name__ == "__main__":
    sys.exit(main())
