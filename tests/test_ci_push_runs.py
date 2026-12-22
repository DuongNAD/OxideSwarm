#!/usr/bin/env python3
"""Tests of scripts/ci_push_runs.py: classification over recorded JSON (no network, stdlib only)."""
import importlib.util
import os
import subprocess
import unittest
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
spec = importlib.util.spec_from_file_location("ci_push_runs", os.path.join(HERE, "..", "scripts", "ci_push_runs.py"))
cpr = importlib.util.module_from_spec(spec)
spec.loader.exec_module(cpr)


def run(rid, conclusion, status="completed"):
    return {"id": rid, "status": status, "conclusion": conclusion, "head_sha": "0123456789abcdef",
            "created_at": "2026-11-16T10:00:00Z", "event": "push", "head_branch": "master"}


def job(jid, name, conclusion, steps=None):
    return {"id": jid, "name": name, "conclusion": conclusion, "steps": steps or []}


def ann(message, title=""):
    return {"annotation_level": "failure", "title": title, "message": message}


class Classify(unittest.TestCase):
    def test_green_and_unfinished_runs_are_skipped(self):
        self.assertIsNone(cpr.classify_run(run(1, "success"), [job(10, "a", "success")]))
        self.assertIsNone(cpr.classify_run(run(2, None, status="in_progress"), [job(11, "a", None)]))

    def test_cancelled_by_an_account(self):
        jobs = [job(10, "fmt", "cancelled"), job(11, "clippy", "success")]
        res = cpr.classify_run(run(3, "cancelled"), jobs, {10: [ann("The run was canceled by @someone.")]})
        self.assertEqual(res, (cpr.CANCELLED, "fmt"))

    def test_never_acquired(self):
        jobs = [job(10, "clippy (macos-latest)", "cancelled")]
        notes = {10: [ann("The job was not acquired by Runner of type hosted even after multiple attempts"),
                      ann("Capacity for macOS arm64 runners is limited", title="notice")]}
        self.assertEqual(cpr.classify_run(run(4, "failure"), jobs, notes), (cpr.NEVER_ACQUIRED, "clippy (macos-latest)"))

    def test_failing_test_from_a_log(self):
        jobs = [job(10, "workspace tests (macos-latest)", "failure",
                    [{"name": "cargo test", "conclusion": "failure"}])]
        logs = {10: "test result: FAILED. 3 passed; 1 failed"}
        self.assertEqual(cpr.classify_run(run(5, "failure"), jobs, {}, logs)[0], cpr.FAILING_TEST)

    def test_failing_test_line_and_python_unittest(self):
        self.assertTrue(cpr.log_has_failed_test("test foo::bar ... FAILED"))
        self.assertTrue(cpr.log_has_failed_test("FAILED (failures=1)"))
        self.assertFalse(cpr.log_has_failed_test("test foo::bar ... ok\ntest result: ok. 3 passed"))

    def test_failed_test_step_without_a_log(self):
        jobs = [job(10, "tests", "failure", [{"name": "run tests", "conclusion": "failure"}])]
        self.assertEqual(cpr.classify_run(run(6, "failure"), jobs)[0], cpr.FAILING_TEST)

    def test_test_step_with_a_log_but_no_failed_test_is_other(self):
        # exit code -1073741502 before cargo started: the step is a test step, the log has no failure
        jobs = [job(10, "workspace tests (windows-latest)", "failure",
                    [{"name": "cargo test --workspace", "conclusion": "failure"}])]
        logs = {10: ""}
        self.assertEqual(cpr.classify_run(run(7, "failure"), jobs, {}, logs)[0], cpr.OTHER)

    def test_toolchain_download_is_other(self):
        jobs = [job(10, "fuzz (tree_manifest)", "failure", [{"name": "dtolnay/rust-toolchain@master", "conclusion": "failure"}])]
        self.assertEqual(cpr.classify_run(run(8, "failure"), jobs, {10: []}, {10: ""})[0], cpr.OTHER)

    def test_priority_failing_test_over_cancelled(self):
        jobs = [job(10, "a", "cancelled"), job(11, "b", "failure")]
        res = cpr.classify_run(run(9, "failure"), jobs, {10: [ann("The run was canceled by @x.")]},
                               {11: "test result: FAILED. 0 passed; 1 failed"})
        self.assertEqual(res, (cpr.FAILING_TEST, "b"))

    def test_run_without_a_failed_job(self):
        res = cpr.classify_run(run(12, "startup_failure"), [])
        self.assertEqual(res[0], cpr.OTHER)


class Summary(unittest.TestCase):
    def test_window_without_failing_test(self):
        lines = [(run(1, "cancelled"), cpr.CANCELLED, "fmt"), (run(2, "failure"), cpr.NEVER_ACQUIRED, "x")]
        s = cpr.window_summary(lines, 20, "2026-11-16", "2026-11-17")
        self.assertIn("NO run with a failing test", s)
        self.assertIn("1 cancelled", s)
        self.assertIn("1 never acquired", s)

    def test_window_with_failing_test(self):
        s = cpr.window_summary([(run(1, "failure"), cpr.FAILING_TEST, "t")], 5, "a", "b")
        self.assertIn("1 run(s) WITH a failing test", s)

    def test_format_line(self):
        line = cpr.format_line(run(77, "failure"), cpr.OTHER, "fuzz")
        self.assertTrue(line.startswith("77  2026-11-16T10:00:00  0123456"))
        self.assertTrue(line.endswith("fuzz"))


class Attempts(unittest.TestCase):
    """A re-run must not hide an earlier attempt (run 49155186513: attempt 1 failed, 2 passed)."""

    def collect(self, runs, answers):
        seen = []

        def fake_gh_json(path):
            seen.append(path)
            if "/workflows/" in path:
                return {"workflow_runs": runs}
            return answers[path]

        with mock.patch.object(cpr, "gh_json", side_effect=fake_gh_json), \
                mock.patch.object(cpr, "fetch_annotations", return_value=[]), \
                mock.patch.object(cpr, "fetch_log_excerpt",
                                  side_effect=lambda repo, job_id: "test a::b ... FAILED" if job_id == 10 else ""):
            lines, completed = cpr.collect("o/r", "ci.yml", "master", "2026-11-16", "2026-11-17")
        return lines, completed, seen

    def test_failure_of_an_earlier_attempt_behind_a_green_rerun(self):
        answers = {
            "repos/o/r/actions/runs/5/attempts/1": run(5, "failure"),
            "repos/o/r/actions/runs/5/attempts/1/jobs?per_page=100&page=1":
                {"jobs": [job(10, "workspace tests (macos-latest)", "failure"), job(11, "fmt", "success")]},
        }
        lines, completed, _ = self.collect([dict(run(5, "success"), run_attempt=2)], answers)
        self.assertEqual([(r["id"], c, d) for r, c, d in lines],
                         [(5, cpr.FAILING_TEST, "attempt 1 of 2: workspace tests (macos-latest)")])
        summary = cpr.window_summary(lines, completed, "a", "b")
        self.assertIn("1 not green", summary)
        self.assertIn("1 run(s) WITH a failing test", summary)

    def test_both_attempts_listed_and_the_run_counted_once(self):
        answers = {
            "repos/o/r/actions/runs/6/attempts/1": run(6, "failure"),
            "repos/o/r/actions/runs/6/attempts/1/jobs?per_page=100&page=1":
                {"jobs": [job(10, "tests", "failure")]},
            "repos/o/r/actions/runs/6/attempts/2/jobs?per_page=100&page=1":
                {"jobs": [job(12, "fuzz", "failure")]},
        }
        lines, completed, _ = self.collect([dict(run(6, "failure"), run_attempt=2)], answers)
        self.assertEqual([(c, d) for _, c, d in lines],
                         [(cpr.FAILING_TEST, "attempt 1 of 2: tests"), (cpr.OTHER, "attempt 2 of 2: fuzz")])
        summary = cpr.window_summary(lines, completed, "a", "b")
        self.assertIn("1 not green", summary)
        self.assertIn("1 run(s) WITH a failing test", summary)

    def test_a_green_run_with_one_attempt_costs_no_more_calls(self):
        lines, completed, seen = self.collect([dict(run(7, "success"), run_attempt=1)], {})
        self.assertEqual((lines, completed, len(seen)), ([], 1, 1))


class Bug137HardeningTests(unittest.TestCase):
    def test_timestamped_github_actions_failed_test_line_detected(self):
        for line in (
            "2026-12-14T07:45:12.1234567Z test foo::bar ... FAILED",
            "\ufeff2026-12-14T07:45:12Z test crate::mod::case ... FAILED",
            "2026-12-14T07:45:12.5Z   test indented::case ... FAILED",
        ):
            self.assertTrue(cpr.log_has_failed_test(line), f"expected match for {line!r}")
        # Non-test line ending in FAILED must still not trigger false positive.
        self.assertFalse(cpr.log_has_failed_test("2026-12-14T07:45:12.123Z download step FAILED"))
        # End-to-end classify_run with a timestamped FAILED line and no summary footer.
        jobs = [job(10, "workspace tests (windows-latest)", "failure")]
        logs = {10: "2026-12-14T07:45:12.1234567Z test worker::smoke ... FAILED"}
        self.assertEqual(cpr.classify_run(run(55, "failure"), jobs, {}, logs), (cpr.FAILING_TEST, "workspace tests (windows-latest)"))

    def test_invalid_days_or_date_window_rejected(self):
        with mock.patch.object(cpr, "collect", side_effect=AssertionError("collect must not be called")):
            for bad_argv in (
                ["--repo", "DuongNAD/OxideSwarm", "--days", "0"],
                ["--repo", "DuongNAD/OxideSwarm", "--days", "-3"],
                ["--repo", "DuongNAD/OxideSwarm", "--since", "2026-12-15", "--until", "2026-12-14"],
                ["--repo", "DuongNAD/OxideSwarm", "--since", "2026-12-14", "--until", "2026-12-14"],
                ["--repo", "DuongNAD/OxideSwarm", "--since", "not-a-date"],
                ["--repo", "DuongNAD/OxideSwarm", "--until", "2026-99-99"],
            ):
                with self.assertRaises(RuntimeError, msg=f"expected RuntimeError for {bad_argv}"):
                    cpr.main(bad_argv)

    def test_fetch_runs_url_encodes_branch_and_workflow(self):
        seen_paths = []

        def fake_gh_json(path):
            seen_paths.append(path)
            return {"workflow_runs": []}

        with mock.patch.object(cpr, "gh_json", side_effect=fake_gh_json):
            cpr.fetch_runs("DuongNAD/OxideSwarm", "ci.yml", "release/0.4.10-q108", "2026-12-14", "2026-12-15")
        self.assertEqual(len(seen_paths), 1)
        self.assertIn("branch=release%2F0.4.10-q108", seen_paths[0])

    def test_gh_handles_missing_binary_and_timeout_cleanly(self):
        with mock.patch.object(cpr.subprocess, "run", side_effect=FileNotFoundError("gh")):
            with self.assertRaises(RuntimeError):
                cpr.gh(["api", "repos/a/b"])
            self.assertIsNone(cpr.gh(["api", "repos/a/b"], check=False))

        seen_kwargs = []

        def fake_timeout(*args, **kwargs):
            seen_kwargs.append(kwargs)
            raise subprocess.TimeoutExpired(cmd=["gh"], timeout=kwargs.get("timeout", 0))

        with mock.patch.object(cpr.subprocess, "run", side_effect=fake_timeout), mock.patch.object(cpr.time, "sleep"):
            with self.assertRaises(RuntimeError):
                cpr.gh(["api", "repos/a/b"])
            self.assertIsNone(cpr.gh(["api", "repos/a/b"], check=False))
        self.assertTrue(all(kw.get("timeout", 0) > 0 for kw in seen_kwargs), seen_kwargs)

    def test_fetch_annotations_tolerates_malformed_json(self):
        with mock.patch.object(cpr, "gh", return_value="<html>502 Bad Gateway</html>"):
            self.assertEqual(cpr.fetch_annotations("DuongNAD/OxideSwarm", 123), [])


if __name__ == "__main__":
    unittest.main()
