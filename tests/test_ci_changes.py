#!/usr/bin/env python3
"""Tests for scripts/ci_changes.py, scripts/ci_heartbeat.py, and CI-2 macOS load-reduction workflows (stdlib only)."""
import importlib.util
import io
import json
import os
import re
import subprocess
import sys
import tempfile
import time
import unittest
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.abspath(os.path.join(HERE, ".."))
SCRIPT_PATH = os.path.join(ROOT, "scripts", "ci_changes.py")
HEARTBEAT_SCRIPT_PATH = os.path.join(ROOT, "scripts", "ci_heartbeat.py")
CI_YML_PATH = os.path.join(ROOT, ".github", "workflows", "ci.yml")
RELEASE_YML_PATH = os.path.join(ROOT, ".github", "workflows", "release.yml")


def load_ci_changes():
    spec = importlib.util.spec_from_file_location("ci_changes", SCRIPT_PATH)
    if spec is None or spec.loader is None:
        raise ImportError(f"cannot load {SCRIPT_PATH}")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def read_text(path):
    with open(path, encoding="utf-8") as fh:
        return fh.read()


def job_block(yml_text, job_id):
    marker = f"\n  {job_id}:\n"
    idx = yml_text.index(marker)
    rest = yml_text[idx + 1 :]
    m = re.search(r"\n  [a-zA-Z0-9_-]+:\n", rest)
    return rest if m is None else rest[: m.start()]


class ClassifierTests(unittest.TestCase):
    def test_is_docs_only_allowlist_and_fail_closed(self):
        mod = load_ci_changes()
        self.assertFalse(mod.is_docs_only([]))
        self.assertFalse(mod.is_docs_only([""]))
        self.assertFalse(mod.is_docs_only(["../README.md"]))
        self.assertFalse(mod.is_docs_only(["/docs/README.md"]))
        self.assertTrue(mod.is_docs_only(["README.md"]))
        self.assertTrue(
            mod.is_docs_only(
                [
                    "CHANGELOG.md",
                    "docs/guides/foo.md",
                    "docs/design/0116-cut-macos-ci-load.md",
                    "packaging/README.md",
                ]
            )
        )
        self.assertTrue(
            mod.is_docs_only(
                [
                    "benchmarks/endurance/results/2026-12-02.json",
                    "benchmarks/model-bringup/results/note.md",
                ]
            )
        )
        self.assertFalse(mod.is_docs_only(["benchmarks/endurance/endurance.py"]))
        self.assertFalse(mod.is_docs_only(["docs/README.md", "crates/cli/src/lib.rs"]))
        self.assertFalse(mod.is_docs_only([".github/workflows/ci.yml"]))
        self.assertFalse(mod.is_docs_only(["Cargo.toml"]))
        self.assertFalse(mod.is_docs_only(["CITATION.cff"]))

    def test_is_android_path_and_needs_android(self):
        mod = load_ci_changes()
        for yes in (
            "packaging/android/app/build.gradle.kts",
            "packaging/android/app/control/build.gradle.kts",
            "packaging/android/build_android_jni.sh",
            "crates/android_bridge/src/lib.rs",
            "crates/control/src/lib.rs",
            "crates/control_bridge/src/lib.rs",
            "crates/worker/src/lib.rs",
            "crates/core/src/protocol.rs",
            ".github/workflows/ci.yml",
            "scripts/ci_changes.py",
        ):
            self.assertTrue(mod.is_android_path(yes), f"expected True for {yes!r}")
        for no in (
            "",
            "/packaging/android/app/build.gradle.kts",
            "../packaging/android/app/build.gradle.kts",
            "packaging/android/app/build.gradle.kts\n",
            "packaging\\android\\app\\build.gradle.kts",
            "crates/cli/src/main.rs",
            "crates/master/src/main.rs",
            "README.md",
            "docs/design/0128-android-app.md",
            "Cargo.toml",
        ):
            self.assertFalse(mod.is_android_path(no), f"expected False for {no!r}")

        # Fail closed when paths are unknown or empty.
        self.assertTrue(mod.needs_android(None))
        self.assertTrue(mod.needs_android([]))
        self.assertFalse(mod.needs_android(["README.md", "crates/cli/src/lib.rs"]))
        self.assertTrue(mod.needs_android(["README.md", "crates/worker/src/lib.rs"]))

    def test_compute_outputs_matrix_selection(self):
        mod = load_ci_changes()
        full_all = '["ubuntu-latest", "macos-latest", "windows-latest"]'
        full_unix = '["ubuntu-latest", "macos-latest"]'
        pr_workspace = '["ubuntu-latest", "windows-latest"]'
        docs_list = '["ubuntu-latest"]'

        self.assertEqual(
            mod.compute_outputs("pull_request", ["docs/README.md", "README.md"]),
            {
                "docs_only": "true",
                "os_all": docs_list,
                "os_unix": docs_list,
                "os_workspace": docs_list,
                "macos_tier": "none",
                "run_android": "false",
            },
        )
        self.assertEqual(
            mod.compute_outputs("pull_request", ["docs/README.md", "Cargo.toml"]),
            {
                "docs_only": "false",
                "os_all": full_all,
                "os_unix": full_unix,
                "os_workspace": pr_workspace,
                "macos_tier": "pr-reduced",
                "run_android": "false",
            },
        )
        self.assertEqual(
            mod.compute_outputs("pull_request", ["packaging/android/app/build.gradle.kts"]),
            {
                "docs_only": "false",
                "os_all": full_all,
                "os_unix": full_unix,
                "os_workspace": pr_workspace,
                "macos_tier": "pr-reduced",
                "run_android": "true",
            },
        )
        self.assertEqual(
            mod.compute_outputs("pull_request", []),
            {
                "docs_only": "false",
                "os_all": full_all,
                "os_unix": full_unix,
                "os_workspace": pr_workspace,
                "macos_tier": "pr-reduced",
                "run_android": "true",
            },
        )
        self.assertEqual(
            mod.compute_outputs("pull_request", None),
            {
                "docs_only": "false",
                "os_all": full_all,
                "os_unix": full_unix,
                "os_workspace": pr_workspace,
                "macos_tier": "pr-reduced",
                "run_android": "true",
            },
        )
        self.assertEqual(
            mod.compute_outputs("push", ["README.md"]),
            {
                "docs_only": "false",
                "os_all": full_all,
                "os_unix": full_unix,
                "os_workspace": full_all,
                "macos_tier": "full",
                "run_android": "true",
            },
        )
        self.assertEqual(
            mod.compute_outputs("workflow_dispatch", ["docs/BACKLOG.md"]),
            {
                "docs_only": "false",
                "os_all": full_all,
                "os_unix": full_unix,
                "os_workspace": full_all,
                "macos_tier": "full",
                "run_android": "true",
            },
        )
        self.assertEqual(
            mod.compute_outputs("", ["README.md"]),
            {
                "docs_only": "false",
                "os_all": full_all,
                "os_unix": full_unix,
                "os_workspace": full_all,
                "macos_tier": "full",
                "run_android": "true",
            },
        )


class GitCliTests(unittest.TestCase):
    def _git(self, cwd, *args):
        subprocess.run(
            ["git", *args],
            cwd=cwd,
            check=True,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            text=True,
        )

    def _run_cli(self, repo, event_name):
        with tempfile.NamedTemporaryFile("w+", encoding="utf-8", delete=False) as out:
            out_path = out.name
        try:
            env = dict(os.environ)
            env["GITHUB_EVENT_NAME"] = event_name
            proc = subprocess.run(
                [sys.executable, SCRIPT_PATH, "--github-output", out_path],
                cwd=repo,
                env=env,
                capture_output=True,
                text=True,
                check=True,
            )
            parsed = {}
            for line in read_text(out_path).splitlines():
                k, v = line.split("=", 1)
                parsed[k] = v
            return parsed, proc.stdout
        finally:
            if os.path.exists(out_path):
                os.unlink(out_path)

    def test_pr_merge_commit_docs_only_vs_mixed_and_fail_closed(self):
        with tempfile.TemporaryDirectory() as tmp:
            self._git(tmp, "init", "-b", "master")
            self._git(tmp, "config", "user.name", "Test")
            self._git(tmp, "config", "user.email", "test@example.com")
            with open(os.path.join(tmp, "README.md"), "w", encoding="utf-8") as fh:
                fh.write("# Test\n")
            with open(os.path.join(tmp, "lib.rs"), "w", encoding="utf-8") as fh:
                fh.write("pub fn a() {}\n")
            self._git(tmp, "add", ".")
            self._git(tmp, "commit", "-m", "base")

            # 1) Docs-only PR branch merged into master with --no-ff
            self._git(tmp, "checkout", "-b", "docs-pr", "master")
            os.makedirs(os.path.join(tmp, "docs"), exist_ok=True)
            os.makedirs(os.path.join(tmp, "benchmarks", "sweep", "results"), exist_ok=True)
            with open(os.path.join(tmp, "docs", "guide.md"), "w", encoding="utf-8") as fh:
                fh.write("guide\n")
            with open(
                os.path.join(tmp, "benchmarks", "sweep", "results", "run.json"),
                "w",
                encoding="utf-8",
            ) as fh:
                fh.write("{}\n")
            self._git(tmp, "add", ".")
            self._git(tmp, "commit", "-m", "docs change")
            self._git(tmp, "checkout", "master")
            self._git(tmp, "merge", "--no-ff", "docs-pr", "-m", "merge docs")

            out_docs, _ = self._run_cli(tmp, "pull_request")
            self.assertEqual(out_docs["docs_only"], "true")
            self.assertEqual(json.loads(out_docs["os_all"]), ["ubuntu-latest"])
            self.assertEqual(json.loads(out_docs["os_unix"]), ["ubuntu-latest"])
            self.assertEqual(json.loads(out_docs["os_workspace"]), ["ubuntu-latest"])
            self.assertEqual(out_docs["macos_tier"], "none")
            self.assertEqual(out_docs["run_android"], "false")

            # Non-PR event on the same merge commit stays fail-closed (full CI)
            out_push, _ = self._run_cli(tmp, "push")
            self.assertEqual(out_push["docs_only"], "false")
            self.assertEqual(
                json.loads(out_push["os_all"]),
                ["ubuntu-latest", "macos-latest", "windows-latest"],
            )
            self.assertEqual(
                json.loads(out_push["os_workspace"]),
                ["ubuntu-latest", "macos-latest", "windows-latest"],
            )
            self.assertEqual(out_push["macos_tier"], "full")
            self.assertEqual(out_push["run_android"], "true")

            # 2) Mixed code + docs PR merge commit (outside Android paths) skips android-app
            self._git(tmp, "checkout", "-b", "code-pr", "master")
            with open(os.path.join(tmp, "docs", "note.md"), "w", encoding="utf-8") as fh:
                fh.write("note\n")
            with open(os.path.join(tmp, "lib.rs"), "w", encoding="utf-8") as fh:
                fh.write("pub fn b() {}\n")
            self._git(tmp, "add", ".")
            self._git(tmp, "commit", "-m", "code + docs")
            self._git(tmp, "checkout", "master")
            self._git(tmp, "merge", "--no-ff", "code-pr", "-m", "merge code")

            out_code, _ = self._run_cli(tmp, "pull_request")
            self.assertEqual(out_code["docs_only"], "false")
            self.assertEqual(
                json.loads(out_code["os_all"]),
                ["ubuntu-latest", "macos-latest", "windows-latest"],
            )
            self.assertEqual(
                json.loads(out_code["os_unix"]),
                ["ubuntu-latest", "macos-latest"],
            )
            self.assertEqual(
                json.loads(out_code["os_workspace"]),
                ["ubuntu-latest", "windows-latest"],
            )
            self.assertEqual(out_code["macos_tier"], "pr-reduced")
            self.assertEqual(out_code["run_android"], "false")

            # 2b) PR touching packaging/android/ enables run_android
            self._git(tmp, "checkout", "-b", "android-pr", "master")
            os.makedirs(os.path.join(tmp, "packaging", "android", "app"), exist_ok=True)
            with open(
                os.path.join(tmp, "packaging", "android", "app", "build.gradle.kts"),
                "w",
                encoding="utf-8",
            ) as fh:
                fh.write("// android\n")
            self._git(tmp, "add", ".")
            self._git(tmp, "commit", "-m", "android change")
            self._git(tmp, "checkout", "master")
            self._git(tmp, "merge", "--no-ff", "android-pr", "-m", "merge android")

            out_android, _ = self._run_cli(tmp, "pull_request")
            self.assertEqual(out_android["docs_only"], "false")
            self.assertEqual(out_android["run_android"], "true")

            # 3) Single-parent commit without HEAD^2 fails closed (never docs-only, runs android)
            with open(os.path.join(tmp, "README.md"), "w", encoding="utf-8") as fh:
                fh.write("# Amended\n")
            self._git(tmp, "add", "README.md")
            self._git(tmp, "commit", "-m", "direct commit")
            out_single, _ = self._run_cli(tmp, "pull_request")
            self.assertEqual(out_single["docs_only"], "false")
            self.assertEqual(out_single["macos_tier"], "pr-reduced")
            self.assertEqual(out_single["run_android"], "true")


class WorkflowContractTests(unittest.TestCase):
    def test_ci_yml_structure_and_pinning(self):
        ci = read_text(CI_YML_PATH)
        self.assertIn("branches: [master, 'release/*']", ci)

        changes = job_block(ci, "changes")
        self.assertIn("runs-on: ubuntu-latest", changes)
        self.assertIn("fetch-depth: 2", changes)
        self.assertIn("scripts/ci_changes.py", changes)
        self.assertIn("os_workspace: ${{ steps.detect.outputs.os_workspace }}", changes)
        self.assertIn("macos_tier: ${{ steps.detect.outputs.macos_tier }}", changes)
        self.assertIn("run_android: ${{ steps.detect.outputs.run_android }}", changes)

        for j in ("clippy", "test", "agent-bridge"):
            blk = job_block(ci, j)
            self.assertIn("needs: changes", blk, j)
            self.assertIn("os: ${{ fromJson(needs.changes.outputs.os_all) }}", blk, j)

        for j in ("gpu-wgpu", "workspace-test"):
            blk = job_block(ci, j)
            self.assertIn("needs: changes", blk, j)
            self.assertIn("os: ${{ fromJson(needs.changes.outputs.os_workspace) }}", blk, j)

        unit = job_block(ci, "test")
        self.assertIn("cargo test --workspace --lib --locked", unit)
        self.assertIn(
            "if: matrix.os == 'macos-latest' && needs.changes.outputs.macos_tier == 'pr-reduced'",
            unit,
        )
        self.assertIn(
            "cargo test -p rusty_grid_worker --test test_feat3_os_isolation --locked",
            unit,
        )
        self.assertIn(
            "if: matrix.os != 'macos-latest' || needs.changes.outputs.macos_tier == 'full'",
            unit,
        )

        sec5 = job_block(ci, "sec5-hardened-runner")
        self.assertIn("needs: changes", sec5)
        self.assertIn("os: ${{ fromJson(needs.changes.outputs.os_unix) }}", sec5)
        self.assertIn("cargo test -p rusty_grid_worker --test test_sec5_hardened_runner --locked", sec5)

        launcher = job_block(ci, "launcher-scripts")
        self.assertIn("name: launcher scripts (ubuntu-latest)", launcher)
        self.assertIn("runs-on: ubuntu-latest", launcher)
        self.assertNotIn("macos-latest", launcher)

        bridge = job_block(ci, "agent-bridge")
        self.assertIn("timeout-minutes: 20", bridge)
        self.assertIn("tests/test_ci_changes.py", bridge)
        self.assertIn("if: runner.os == 'macOS'", bridge)
        self.assertIn('export PATH="/bin:$PATH"', bridge)
        self.assertIn("python3 tests/test_launcher_scripts.py", bridge)

        gate = job_block(ci, "ci-required")
        self.assertIn("name: ci required", gate)
        self.assertIn("always()", gate)
        for dep in (
            "changes",
            "fmt",
            "clippy",
            "gpu-wgpu",
            "test",
            "workspace-test",
            "sec5-hardened-runner",
            "launcher-scripts",
            "agent-bridge",
            "audit",
            "deny",
        ):
            self.assertIn(dep, gate)
        # AND-1 (design 0128): android-app is non-required and must not gate ci-required.
        self.assertNotIn("android-app", gate)

        # Ensure no job-level `if:` line references `matrix.` (invalid in GitHub Actions).
        for line in ci.splitlines():
            if line.startswith("    if:"):
                self.assertNotIn("matrix.", line)

        # Every external `uses:` action must be pinned to a 40-hex SHA; local reusable workflows
        # (`./.github/workflows/*.yml`) are pinned by the repository commit itself.
        for line in ci.splitlines():
            if "uses:" in line and not line.lstrip().startswith("#"):
                if "uses: ./.github/workflows/" in line:
                    continue
                self.assertRegex(line, r"@[0-9a-f]{40}\b", f"unpinned action in ci.yml: {line}")

    def test_ci_yml_android_app_job_and_wrapper(self):
        ci = read_text(CI_YML_PATH)
        android_caller = job_block(ci, "android-app")
        self.assertIn("name: android app", android_caller)
        self.assertIn("needs: changes", android_caller)
        self.assertIn("needs.changes.outputs.run_android == 'true'", android_caller)
        self.assertIn("uses: ./.github/workflows/android.yml", android_caller)

        android_yml_path = os.path.join(ROOT, ".github", "workflows", "android.yml")
        self.assertTrue(os.path.isfile(android_yml_path), "missing .github/workflows/android.yml")
        android_yml = read_text(android_yml_path)
        self.assertIn("workflow_call:", android_yml)
        self.assertIn("branches: ['android-ci/**']", android_yml)
        self.assertIn("permissions:\n  contents: read", android_yml)
        self.assertIn("cancel-in-progress: true", android_yml)
        self.assertNotIn("secrets.", android_yml)
        for line in android_yml.splitlines():
            if "uses:" in line and not line.lstrip().startswith("#"):
                self.assertRegex(
                    line, r"@[0-9a-f]{40}\b", f"unpinned action in android.yml: {line}"
                )

        android = job_block(android_yml, "android-app")
        self.assertIn("name: android app", android)
        self.assertIn("runs-on: ubuntu-latest", android)
        self.assertIn("aarch64-linux-android,x86_64-linux-android", android)
        self.assertIn("build_android_jni.sh --release --locked --target aarch64-linux-android", android)
        self.assertIn("build_android_jni.sh --release --locked --target x86_64-linux-android", android)
        self.assertIn("build_android_jni.sh --crate control --release --locked --target aarch64-linux-android", android)
        self.assertIn("build_android_jni.sh --crate control --release --locked --target x86_64-linux-android", android)
        self.assertIn("./gradlew --no-daemon --stacktrace assembleDebug lintDebug testDebugUnitTest", android)
        self.assertIn("lib/arm64-v8a/liboxideworker.so", android)
        self.assertIn("lib/x86_64/liboxideworker.so", android)
        self.assertIn("lib/arm64-v8a/liboxidecontrol.so", android)
        self.assertIn("lib/x86_64/liboxidecontrol.so", android)
        self.assertIn("Worker APK must NOT contain liboxidecontrol.so", android)
        self.assertIn("Control APK must NOT contain liboxideworker.so", android)
        self.assertIn("android.permission.USE_BIOMETRIC", android)
        self.assertIn("retention-days: 14", android)

        mod = load_ci_changes()
        self.assertTrue(mod.is_android_path(".github/workflows/android.yml"))

        app_root = os.path.join(ROOT, "packaging", "android", "app")
        # Broken top-level symlink packaging/android/app/src must stay removed (AND-1).
        self.assertFalse(os.path.lexists(os.path.join(app_root, "src")))
        gradlew = os.path.join(app_root, "gradlew")
        gradlew_bat = os.path.join(app_root, "gradlew.bat")
        wrapper_jar = os.path.join(app_root, "gradle", "wrapper", "gradle-wrapper.jar")
        wrapper_props = os.path.join(app_root, "gradle", "wrapper", "gradle-wrapper.properties")
        for p in (gradlew, gradlew_bat, wrapper_jar, wrapper_props):
            self.assertTrue(os.path.isfile(p), f"missing wrapper file: {p}")
        with open(gradlew, "rb") as fh:
            gradlew_bytes = fh.read()
        self.assertNotIn(b"\r", gradlew_bytes, "gradlew must use LF line endings")
        self.assertIn(b"org.gradle.wrapper.GradleWrapperMain", gradlew_bytes)
        props_text = read_text(wrapper_props)
        self.assertIn("gradle-8.5-bin.zip", props_text)
        self.assertRegex(props_text, r"distributionSha256Sum=[0-9a-f]{64}\b")
        for density in ("mdpi", "hdpi", "xhdpi", "xxhdpi", "xxxhdpi"):
            icon = os.path.join(
                app_root, "app", "src", "main", "res", f"mipmap-{density}", "ic_launcher.png"
            )
            self.assertTrue(os.path.isfile(icon), f"missing API 24/25 launcher icon: {icon}")

    def test_release_yml_darwin_gate_and_pinning(self):
        rel = read_text(RELEASE_YML_PATH)
        self.assertIn("branches: [master]", rel)
        self.assertIn("tags: ['v*']", rel)
        self.assertIn("'.github/workflows/release.yml'", rel)
        self.assertIn("'Cargo.toml'", rel)
        self.assertIn("'Cargo.lock'", rel)

        plan = job_block(rel, "plan")
        self.assertIn("runs-on: ubuntu-latest", plan)
        self.assertIn("pull_request", plan)
        self.assertIn("aarch64-apple-darwin", plan)
        self.assertIn("x86_64-apple-darwin", plan)
        self.assertIn("outputs:", plan)

        build = job_block(rel, "build")
        self.assertIn("needs: plan", build)
        self.assertIn("include: ${{ fromJson(needs.plan.outputs.targets) }}", build)

        for line in rel.splitlines():
            if "uses:" in line and not line.lstrip().startswith("#"):
                self.assertRegex(line, r"@[0-9a-f]{40}\b", f"unpinned action in release.yml: {line}")


class Bug143HardeningTests(unittest.TestCase):
    def test_changed_files_from_pr_merge_fails_closed_on_missing_or_timed_out_git(self):
        mod = load_ci_changes()
        with mock.patch.object(mod.subprocess, "run", side_effect=FileNotFoundError("git")):
            self.assertIsNone(mod.changed_files_from_pr_merge())

        seen_kwargs = []

        def fake_timeout(*args, **kwargs):
            seen_kwargs.append(kwargs)
            raise subprocess.TimeoutExpired(cmd=args[0], timeout=kwargs.get("timeout", 0))

        with mock.patch.object(mod.subprocess, "run", side_effect=fake_timeout):
            self.assertIsNone(mod.changed_files_from_pr_merge())
        self.assertTrue(seen_kwargs and all(kw.get("timeout", 0) > 0 for kw in seen_kwargs), seen_kwargs)

    def test_is_doc_path_rejects_control_characters(self):
        mod = load_ci_changes()
        for bad in ("README.md\n", "docs/guide.md\r", "docs/note.md\x00", "docs/sub\nfile.md"):
            self.assertFalse(mod.is_doc_path(bad), f"expected False for {bad!r}")

    def test_github_output_refuses_trailing_sep_directory_and_links(self):
        mod = load_ci_changes()
        with tempfile.TemporaryDirectory() as tmp:
            adir = os.path.join(tmp, "adir")
            os.makedirs(adir)
            for bad_out in (adir, os.path.join(tmp, "out.txt") + os.sep):
                with mock.patch.dict(os.environ, {"GITHUB_EVENT_NAME": "push"}):
                    rc = mod.main(["--github-output", bad_out])
                self.assertEqual(rc, 2, f"expected exit 2 for {bad_out!r}, got {rc}")

            if os.name == "nt":
                outside = os.path.join(tmp, "outside")
                os.makedirs(outside)
                junc = os.path.join(tmp, "junc_out")
                res = subprocess.run(
                    ["cmd.exe", "/C", "mklink", "/J", junc, outside],
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(res.returncode, 0, res.stderr)
                with mock.patch.dict(os.environ, {"GITHUB_EVENT_NAME": "push"}):
                    rc = mod.main(["--github-output", os.path.join(junc, "gh_out.txt")])
                self.assertEqual(rc, 2)
                self.assertFalse(os.path.exists(os.path.join(outside, "gh_out.txt")))
            else:
                outside = os.path.join(tmp, "outside")
                os.makedirs(outside)
                sentinel = os.path.join(outside, "sentinel.txt")
                with open(sentinel, "w", encoding="utf-8") as fh:
                    fh.write("keep")
                sym_file = os.path.join(tmp, "sym_out.txt")
                os.symlink(sentinel, sym_file)
                with mock.patch.dict(os.environ, {"GITHUB_EVENT_NAME": "push"}):
                    rc = mod.main(["--github-output", sym_file])
                self.assertEqual(rc, 2)
                with open(sentinel, encoding="utf-8") as fh:
                    self.assertEqual(fh.read(), "keep")

                sym_dir = os.path.join(tmp, "sym_out_dir")
                os.symlink(outside, sym_dir)
                with mock.patch.dict(os.environ, {"GITHUB_EVENT_NAME": "push"}):
                    rc = mod.main(["--github-output", os.path.join(sym_dir, "gh_out.txt")])
                self.assertEqual(rc, 2)
                self.assertFalse(os.path.exists(os.path.join(outside, "gh_out.txt")))

                if hasattr(os, "mkfifo"):
                    fifo = os.path.join(tmp, "out.fifo")
                    os.mkfifo(fifo)
                    with mock.patch.dict(os.environ, {"GITHUB_EVENT_NAME": "push"}):
                        rc = mod.main(["--github-output", fifo])
                    self.assertEqual(rc, 2)


def load_ci_heartbeat():
    spec = importlib.util.spec_from_file_location("ci_heartbeat", HEARTBEAT_SCRIPT_PATH)
    if spec is None or spec.loader is None:
        raise ImportError(f"cannot load {HEARTBEAT_SCRIPT_PATH}")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class CiHeartbeatTests(unittest.TestCase):
    def _run_main(self, argv):
        mod = load_ci_heartbeat()
        out_buf = io.BytesIO()
        err_buf = io.StringIO()

        class FakeStdout:
            def __init__(self, buf):
                self.buffer = buf

        with mock.patch.object(sys, "stdout", FakeStdout(out_buf)), mock.patch.object(sys, "stderr", err_buf):
            try:
                rc = mod.main(argv)
            except SystemExit as exc:
                rc = exc.code if isinstance(exc.code, int) else 2
        return rc, out_buf.getvalue().decode("utf-8", "replace"), err_buf.getvalue()

    def test_passthrough_output_log_and_exit_code(self):
        with tempfile.TemporaryDirectory() as tmp:
            log_path = os.path.join(tmp, "nested", "run.log")
            rc, out, _ = self._run_main(
                [
                    "--log",
                    log_path,
                    "--interval",
                    "5",
                    "--",
                    sys.executable,
                    "-c",
                    "import sys; print('hello-out'); print('hello-err', file=sys.stderr); sys.exit(7)",
                ]
            )
            self.assertEqual(rc, 7)
            self.assertIn("hello-out", out)
            self.assertIn("hello-err", out)
            with open(log_path, encoding="utf-8") as fh:
                logged = fh.read()
            self.assertIn("hello-out", logged)
            self.assertIn("hello-err", logged)

            # Missing executable returns 127 cleanly.
            rc_missing, _, err_missing = self._run_main(
                ["--log", os.path.join(tmp, "miss.log"), "--", "definitely_not_a_real_ox_binary_xyz"]
            )
            self.assertEqual(rc_missing, 127)
            self.assertIn("cannot start", err_missing)

    def test_heartbeat_emits_while_running_and_joins_before_return(self):
        with tempfile.TemporaryDirectory() as tmp:
            log_path = os.path.join(tmp, "beat.log")
            rc, out, _ = self._run_main(
                [
                    "--log",
                    log_path,
                    "--interval",
                    "0.08",
                    "--",
                    sys.executable,
                    "-c",
                    "import time; print('step-one', flush=True); time.sleep(0.28); print('step-two', flush=True)",
                ]
            )
            self.assertEqual(rc, 0)
            self.assertIn("[heartbeat ", out)
            self.assertIn("last output line: step-one", out)
            self.assertIn("step-two", out)
            with open(log_path, encoding="utf-8") as fh:
                logged = fh.read()
            self.assertIn("step-one", logged)
            self.assertIn("step-two", logged)

    def test_rejects_non_positive_or_non_finite_interval(self):
        with tempfile.TemporaryDirectory() as tmp:
            log_path = os.path.join(tmp, "bad_interval.log")
            marker = os.path.join(tmp, "should_not_exist")
            for bad in ("0", "-1", "nan", "inf", "-inf"):
                rc, _, err = self._run_main(
                    [
                        "--log",
                        log_path,
                        "--interval",
                        bad,
                        "--",
                        sys.executable,
                        "-c",
                        f"open({marker!r}, 'w').write('ran')",
                    ]
                )
                self.assertEqual(rc, 2, f"expected exit 2 for --interval {bad!r}, got {rc}, err={err!r}")
                self.assertIn("interval", err.lower())
                self.assertFalse(os.path.exists(marker), f"child should not run for --interval {bad!r}")

    def test_rejects_trailing_sep_directory_and_links_as_log_path(self):
        with tempfile.TemporaryDirectory() as tmp:
            existing_dir = os.path.join(tmp, "adir")
            os.makedirs(existing_dir)
            for bad_log in (existing_dir, os.path.join(tmp, "trail.log") + os.sep):
                rc, _, err = self._run_main(
                    ["--log", bad_log, "--", sys.executable, "-c", "print('x')"]
                )
                self.assertEqual(rc, 2, f"expected exit 2 for {bad_log!r}, got {rc}, err={err!r}")

            if os.name == "nt":
                outside = os.path.join(tmp, "outside")
                os.makedirs(outside)
                junc = os.path.join(tmp, "junc_dir")
                res = subprocess.run(
                    ["cmd.exe", "/C", "mklink", "/J", junc, outside],
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(res.returncode, 0, res.stderr)
                for bad_log in (
                    os.path.join(junc, "run.log"),
                    os.path.join(junc, "nested", "run.log"),
                ):
                    rc, _, err = self._run_main(
                        ["--log", bad_log, "--", sys.executable, "-c", "print('x')"]
                    )
                    self.assertEqual(rc, 2, f"expected exit 2 for {bad_log!r}, got {rc}, err={err!r}")
                self.assertFalse(os.path.exists(os.path.join(outside, "run.log")))
                self.assertFalse(os.path.exists(os.path.join(outside, "nested")))
            else:
                outside = os.path.join(tmp, "outside")
                os.makedirs(outside)
                sentinel = os.path.join(outside, "sentinel.txt")
                with open(sentinel, "w", encoding="utf-8") as fh:
                    fh.write("keep")
                sym_file = os.path.join(tmp, "sym.log")
                os.symlink(sentinel, sym_file)
                rc, _, err = self._run_main(
                    ["--log", sym_file, "--", sys.executable, "-c", "print('x')"]
                )
                self.assertEqual(rc, 2, f"expected exit 2 for symlink log, got {rc}, err={err!r}")
                with open(sentinel, encoding="utf-8") as fh:
                    self.assertEqual(fh.read(), "keep")

                sym_dir = os.path.join(tmp, "sym_dir")
                os.symlink(outside, sym_dir)
                for bad_log in (
                    os.path.join(sym_dir, "run.log"),
                    os.path.join(sym_dir, "nested", "run.log"),
                ):
                    rc, _, err = self._run_main(
                        ["--log", bad_log, "--", sys.executable, "-c", "print('x')"]
                    )
                    self.assertEqual(rc, 2, f"expected exit 2 for {bad_log!r}, got {rc}, err={err!r}")
                self.assertFalse(os.path.exists(os.path.join(outside, "run.log")))
                self.assertFalse(os.path.exists(os.path.join(outside, "nested")))

                if hasattr(os, "mkfifo"):
                    fifo = os.path.join(tmp, "out.fifo")
                    os.mkfifo(fifo)
                    rc, _, err = self._run_main(
                        ["--log", fifo, "--", sys.executable, "-c", "print('x')"]
                    )
                    self.assertEqual(rc, 2, f"expected exit 2 for fifo log, got {rc}, err={err!r}")

    def _run_leftover_child_case(self, exit_code: int):
        with tempfile.TemporaryDirectory() as tmp:
            log_path = os.path.join(tmp, "leftover.log")
            pid_file = os.path.join(tmp, "child.pid")
            # Parent prints output, spawns a sleeper grandchild inheriting stdout/stderr, and exits.
            parent_script = (
                "import os, subprocess, sys; "
                "p = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(60)']); "
                f"open({pid_file!r}, 'w', encoding='utf-8').write(str(p.pid)); "
                "print('parent-line-1', flush=True); "
                "print('parent-err-2', file=sys.stderr, flush=True); "
                f"sys.exit({exit_code})"
            )
            t0 = time.monotonic()
            try:
                rc, out, _ = self._run_main(
                    [
                        "--log",
                        log_path,
                        "--interval",
                        "5",
                        "--post-exit-drain",
                        "0.3",
                        "--",
                        sys.executable,
                        "-c",
                        parent_script,
                    ]
                )
                elapsed = time.monotonic() - t0
                with open(log_path, encoding="utf-8") as fh:
                    logged = fh.read()
            finally:
                if os.path.isfile(pid_file):
                    try:
                        with open(pid_file, encoding="utf-8") as pid_fh:
                            child_pid = int(pid_fh.read().strip())
                        if os.name == "nt":
                            subprocess.run(
                                ["taskkill", "/PID", str(child_pid), "/F"],
                                stdout=subprocess.DEVNULL,
                                stderr=subprocess.DEVNULL,
                            )
                        else:
                            os.kill(child_pid, 9)
                    except Exception:
                        pass

            self.assertEqual(rc, exit_code)
            self.assertLess(elapsed, 5.0, f"should return promptly after drain window, took {elapsed:.2f}s")
            for text in (out, logged):
                self.assertIn("parent-line-1", text)
                self.assertIn("parent-err-2", text)
                self.assertIn("leftover process still holds the output", text)

    def test_test138_leftover_child_warns_and_returns_zero(self):
        self._run_leftover_child_case(0)

    def test_test138_failing_command_with_leftover_child_warns_and_preserves_failure(self):
        self._run_leftover_child_case(5)


if __name__ == "__main__":
    unittest.main()
