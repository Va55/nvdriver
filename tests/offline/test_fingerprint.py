import datetime
import importlib.util
import json
import time
import unittest
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[2]
_spec = importlib.util.spec_from_file_location("fingerprint", ROOT / "tools/fingerprint.py")
fp = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(fp)

LOG_A = (
    "cargo fmt\tclippy\t2026-12-17T16:19:46.9751532Z error[E0425]: cannot find value `x` in this scope\n"
    "cargo fmt\tclippy\t2026-12-17T16:19:46.9751533Z   --> /home/runner/work/nvdriver/nvdriver/src/a.rs:123:45\n"
    "cargo fmt\tclippy\t2026-12-17T16:19:46.9751534Z test foo::bar ... ok\n"
    "cargo fmt\tclippy\t2026-12-17T16:19:46.9751535Z test result: FAILED. 3 passed; 2 failed; 0 ignored\n"
    "cargo fmt\tclippy\t2026-12-17T16:19:46.9751536Z ##[error]Process completed with exit code 101.\n"
)
# same failure: other timestamps, runner path, counts, line numbers, exit code, sha
LOG_B = (
    "cargo fmt\tclippy\t2026-12-18T01:02:03.1Z error[E0425]: cannot find value `x` in this scope\n"
    "cargo fmt\tclippy\t2026-12-18T01:02:03.2Z   --> /tmp/other/checkout/src/a.rs:9:1\n"
    "cargo fmt\tclippy\t2026-12-18T01:02:03.3Z test foo::bar ... ok\n"
    "cargo fmt\tclippy\t2026-12-18T01:02:03.4Z test result: FAILED. 40 passed; 7 failed; 1 ignored\n"
    "cargo fmt\tclippy\t2026-12-18T01:02:03.5Z ##[error]Process completed with exit code 2.\n"
)
LOG_OTHER = LOG_A.replace("cannot find value `x`", "mismatched types")
# shape of the failed job in #2949: tests that pass print the errors they expect, long before the failing test
# is named, and there are more than 20 of them
_EXPECTED = "".join(
    f"offline\ttests\t2026-12-25T17:24:3{i % 10}.1Z python3 -m unittest: error: --{name} must be positive\n"
    for i, name in enumerate("abcdefghijklmnopqrstuvwxyz"))
LOG_UNITTEST = _EXPECTED + (
    "offline\ttests\t2026-12-25T17:25:26.1Z test_other (test_mod.Case.test_other) ... FAIL: 1 mismatch(es)\n"
    "offline\ttests\t2026-12-25T17:25:26.2Z ERROR: the bridge is built for 580.178.04\n"
    "offline\ttests\t2026-12-25T17:25:26.3Z ======================================================\n"
    "offline\ttests\t2026-12-25T17:25:26.4Z FAIL: test_ids (test_mod.Case.test_ids)\n"
    "offline\ttests\t2026-12-25T17:25:26.5Z AssertionError: False is not true\n"
    "offline\ttests\t2026-12-25T17:25:26.6Z FAILED (failures=1, skipped=128)\n"
)
# shape of the failed job in #2778: the step names the cause, and only make prints the word "error"
LOG_MAKE = (
    "cargo\tcheck\t2026-12-25T02:05:26.1Z cd /home/runner/work && python3 tools/driver_profile.py generate --check\n"
    "cargo\tcheck\t2026-12-25T02:05:26.2Z stale: reports/driver-profiles/one.json\n"
    "cargo\tcheck\t2026-12-25T02:05:26.3Z driver profiles: 4, STALE\n"
    "cargo\tcheck\t2026-12-25T02:05:26.4Z make: *** [Makefile:84: check] Error 1\n"
)


class Fingerprint(unittest.TestCase):
    def test_same_failure_other_numbers_paths_shas(self):
        self.assertEqual(fp.fingerprint(LOG_A, ["j"]), fp.fingerprint(LOG_B, ["j"]))

    def test_sha_and_hex_are_masked(self):
        a = "error: module built for 6.8.0 deadbeef1234 at 0xffff8800aabb\n"
        b = "error: module built for 6.11.4 cafe00112299 at 0x1000\n"
        self.assertEqual(fp.fingerprint(a), fp.fingerprint(b))

    def test_bearer_tokens_are_redacted_before_paths(self):
        a = "error: Bearer abc/def+ghi=kl"
        b = "error: Bearer abc/def+ghi=xy"
        self.assertEqual(fp.fingerprint(a), fp.fingerprint(b))
        self.assertNotIn("abc/def+ghi", fp.title(a))
        self.assertNotIn("abc/def+ghi", fp.excerpt(a))

    def test_different_error_differs(self):
        self.assertNotEqual(fp.fingerprint(LOG_A, ["j"]), fp.fingerprint(LOG_OTHER, ["j"]))

    def test_different_job_differs_and_order_does_not_matter(self):
        self.assertNotEqual(fp.fingerprint(LOG_A, ["x"]), fp.fingerprint(LOG_A, ["y"]))
        self.assertEqual(fp.fingerprint(LOG_A, ["x", "y"]), fp.fingerprint(LOG_A, ["y", "x"]))

    def test_the_failing_unittest_is_named_first(self):
        want = "FAIL: test_ids (test_mod.Case.test_ids)"
        self.assertEqual(fp.title(LOG_UNITTEST), "Build gate failed on master: " + want)
        self.assertEqual(fp.excerpt(LOG_UNITTEST).splitlines()[0], want)
        self.assertIn("AssertionError: False is not true", fp.excerpt(LOG_UNITTEST))

    def test_another_failing_unittest_differs(self):
        other = LOG_UNITTEST.replace("test_ids", "test_names")
        self.assertNotEqual(fp.fingerprint(LOG_UNITTEST), fp.fingerprint(other))

    def test_python39_unittest_heading_before_make(self):
        heading = "FAIL: test_v1 (__main__.CaseA)"
        log = f"cargo\tcheck\t{heading} (path='/private/build')\n" + LOG_MAKE
        self.assertEqual(fp.error_lines(log)[0], heading)
        self.assertNotEqual(fp.fingerprint(log), fp.fingerprint(log.replace("v1", "v2")))
        self.assertNotEqual(fp.fingerprint(log), fp.fingerprint(log.replace("CaseA", "CaseB")))
        self.assertNotIn("/private/build", fp.title(log))
        self.assertEqual(fp.error_lines("cargo\tcheck\tFAIL: test_v1 (invalid)\n" + LOG_MAKE),
                         fp.error_lines(LOG_MAKE))

    def test_digits_in_test_names_are_significant(self):
        for line in ("FAIL: test_v1 (m.C.test_v1)", "FAIL: test_v1 (m.C.test_v1) (i=1)",
                     "test gpu::test_v1 ... FAILED"):
            with self.subTest(line=line):
                self.assertNotEqual(fp.fingerprint(line), fp.fingerprint(line.replace("v1", "v2")))

    def test_expected_errors_of_passing_tests_do_not_matter(self):
        fewer = LOG_UNITTEST.replace("error: --a must", "error: --new must")
        self.assertEqual(fp.fingerprint(LOG_UNITTEST), fp.fingerprint(fewer))

    def test_make_keeps_the_qualified_test_name_without_subtest_arguments(self):
        heading = "FAIL: test_same (__main__.CaseA.test_same)"
        log = f"cargo\tcheck\t{heading} (path='/private/build')\n" + LOG_MAKE
        self.assertEqual(fp.error_lines(log)[0], heading)
        self.assertNotEqual(fp.fingerprint(log), fp.fingerprint(log.replace("CaseA", "CaseB")))

    def test_named_failure_does_not_hide_make_or_another_step(self):
        log = LOG_UNITTEST + LOG_MAKE + "lint\tcheck\terror: invalid configuration\n"
        for word in ("configuration", "check]"):
            with self.subTest(word=word):
                self.assertNotEqual(fp.fingerprint(log), fp.fingerprint(log.replace(word, "other")))

    def test_failing_cargo_test_is_named_first(self):
        log = "error: unsupported pattern: bogus\ntest gpu::a ... ok\ntest gpu::b ... FAILED\n"
        self.assertEqual(fp.title(log), "Build gate failed on master: test gpu::b ... FAILED")

    def test_make_keeps_only_the_rustc_code_from_compiler_output(self):
        log = "error[E0425]: missing value in /private/build\nmake: *** [Makefile:84: check] Error 1"
        self.assertEqual(fp.error_lines(log), ["error[E0425]", "make: *** [Makefile:84: check] Error 1"])
        self.assertNotEqual(fp.fingerprint(log), fp.fingerprint(log.replace("E0425", "E0308")))
        self.assertNotEqual(fp.fingerprint(log), fp.fingerprint(log.replace("missing value", "other text")))
        self.assertEqual(fp.fingerprint(log), fp.fingerprint(log.replace("/private/build", "/other/path")))
        self.assertNotIn("missing value", fp.excerpt(log))
        self.assertNotIn("/private/build", fp.title(log))
        secret = log.replace("missing value", "token=firstsecret")
        self.assertEqual(fp.fingerprint(secret), fp.fingerprint(secret.replace("firstsecret", "secondsecret")))

    def test_unittest_fixture_headings_before_make(self):
        for fixture, qualified in (("setUpClass", "__main__.C"), ("tearDownClass", "m.C"),
                                   ("setUpModule", "m"), ("tearDownModule", "pkg.m")):
            with self.subTest(fixture=fixture):
                heading = f"ERROR: {fixture} ({qualified})"
                log = heading + "\nmake: *** [Makefile:84: check] Error 1"
                self.assertEqual(fp.error_lines(log)[0], heading)
                self.assertIn(heading, fp.title(log))
        self.assertEqual(fp.error_lines("cargo\tcheck\tERROR: not_a_test (password=secret)\n" + LOG_MAKE),
                         fp.error_lines(LOG_MAKE))

    def test_make_excludes_extraheader_and_preserves_independent_step_errors(self):
        log = "cargo\tcheck\tFAIL: test_a (http.extraheader=private)\n" + LOG_MAKE
        self.assertEqual(fp.error_lines(log), fp.error_lines(LOG_MAKE))
        for prefix in ("lint\tcheck", "cargo\tlint"):
            mixed = log + prefix + "\terror: invalid configuration\n"
            self.assertIn("error: invalid configuration", fp.excerpt(mixed))
            self.assertNotEqual(fp.fingerprint(mixed), fp.fingerprint(log))

    def test_the_key_is_not_truncated_and_ignores_the_workspace_path(self):
        long = "error: " + "x " * 200
        self.assertNotEqual(fp.fingerprint(long + "alpha"), fp.fingerprint(long + "beta"))
        deep = "/home/runner/work/open-gpu-kernel-modules/open-gpu-kernel-modules/src/a.rs:5"
        self.assertEqual(fp.fingerprint(f"error: {deep}: boom"), fp.fingerprint("error: /tmp/x/src/a.rs:5: boom"))

    def test_a_long_run_without_a_slash_is_hashed_in_linear_time(self):
        start = time.monotonic()
        fp.fingerprint("error: " + "-" * 100_000)
        self.assertLess(time.monotonic() - start, 10)

    def test_make_issue_contains_only_the_failure(self):
        error = "make: *** [Makefile:84: check] Error 1"
        self.assertEqual(fp.title(LOG_MAKE), "Build gate failed on master: " + error)
        self.assertEqual(fp.body("abc", "url", "sha", [], LOG_MAKE), fp.body("abc", "url", "sha", [], error))

    def test_other_lines_before_a_make_error_are_not_published(self):
        for line in ("cd /home/runner/work && ./run --user someone", "stale: /home/runner/work/one.json",
                     "stale: one.json --user someone", "hardware tables: 12 rows", "echo error /private/build"):
            for error in ("[Makefile:84: check] Error 1", "No rule to make target 'chekc'.  Stop."):
                with self.subTest(line=line, error=error):
                    log = f"cargo\tcheck\t{line}\ncargo\tcheck\tmake: *** {error}\n"
                    self.assertEqual(fp.excerpt(log), f"make: *** {error}")
                    self.assertEqual(fp.title(log), f"Build gate failed on master: make: *** {error}")

    def test_the_same_make_error_has_one_fingerprint(self):
        bare = "cargo\tcheck\tmake: *** [Makefile:84: check] Error 1\n"
        want = fp.fingerprint(bare)
        for before in ("cd /home/runner/work && ./run\n", "cd /srv && ./run --other\n", "tables: 12 rows\n",
                       "make: *** Waiting for unfinished jobs....\n"):
            with self.subTest(before=before):
                self.assertEqual(fp.fingerprint(before + bare), want)
        self.assertNotEqual(fp.fingerprint(bare.replace("check]", "test]")), want)

    def test_stale_files_have_one_fingerprint(self):
        want = fp.fingerprint(LOG_MAKE)
        for old, new in (("one.json", "two.json"), ("driver profiles: 4, STALE", "driver profiles: 5 (1.2, 3.4), STALE"),
                         ("generate --check", "generate --check --all"),
                         ("stale: reports", "stale: src/a.rs\ncargo\tcheck\tstale: reports")):
            with self.subTest(new=new):
                self.assertIn(old, LOG_MAKE)
                self.assertEqual(fp.fingerprint(LOG_MAKE.replace(old, new)), want)
        self.assertEqual(fp.fingerprint(LOG_MAKE.replace("stale: ", "checked: ")), want)
        self.assertEqual(fp.fingerprint(LOG_MAKE.splitlines()[-1]), want)
        self.assertNotEqual(fp.fingerprint(LOG_MAKE.replace("check]", "test]")), want)

    def test_ok_lines_and_zero_failed_are_not_errors(self):
        log = "test a::error_path ... ok\ntest result: ok. 2 passed; 0 failed\n"
        self.assertEqual(fp.error_lines(log), [])

    def test_ten_errors_is_not_zero_errors(self):
        self.assertEqual(fp.error_lines("error: 0 errors found\nerror: 00 errors found\n"), [])
        log = "=== 2 failed, 10 errors in 3.1s ===\nerror: build stopped after 2,000 errors\n"
        self.assertEqual(fp.error_lines(log), ["=== 2 failed, 10 errors in 3.1s ===",
                                               "error: build stopped after 2,000 errors"])

    def test_unittest_progress_dots_do_not_matter(self):
        self.assertEqual(fp.fingerprint("..x: final state 'failed'\n"),
                         fp.fingerprint("........x: final state 'failed'\n"))

    def test_digit_free_abbreviated_sha_is_masked(self):
        self.assertEqual(fp.fingerprint("error: revision deadbee failed\n"),
                         fp.fingerprint("error: revision abcdefa failed\n"))

    def test_runner_exit_line_alone_falls_back_to_the_log_tail(self):
        a = "lint\tstep\tbad input A\nlint\tstep\t##[error]Process completed with exit code 1.\n"
        b = "lint\tstep\tbad input B\nlint\tstep\t##[error]Process completed with exit code 1.\n"
        self.assertEqual(fp.error_lines(a), [])
        self.assertNotEqual(fp.fingerprint(a), fp.fingerprint(b))
        self.assertIn("bad input A", fp.excerpt(a))

    def test_title_fallback_skips_the_runner_exit_line(self):
        log = "lint\tstep\tbad input A\nlint\tstep\t##[error]Process completed with exit code 1.\n"
        self.assertTrue(fp.title(log).endswith("bad input A"), fp.title(log))

    def test_log_without_error_lines_still_fingerprints(self):
        self.assertEqual(len(fp.fingerprint("one\ntwo\n")), 16)


class Sanitize(unittest.TestCase):
    def test_secret_shapes_are_redacted(self):
        for s in ("ghp_" + "a" * 36, "github_pat_" + "B" * 30, "AKIA" + "A" * 16,
                  "xoxb-1234567890-abcdef", "Bearer abcdefgh12345678",
                  "GITHUB_TOKEN=abc123", "password: hunter2", "x" * 45):
            out = fp.sanitize("log " + s + " end")
            self.assertNotIn(s.split("=")[-1].split(": ")[-1], out, s)
            self.assertIn("[redacted]", out, s)

    def test_long_test_names_are_not_redacted(self):
        name = "test_clock_store_with_non_pie_compiler_default"
        self.assertEqual(fp.sanitize(f"FAIL: {name} (a.B.{name})"), f"FAIL: {name} (a.B.{name})")
        self.assertNotIn(name, fp.sanitize(f"FAIL: {name} (a.B)"))
        self.assertEqual(fp.fingerprint(f"FAIL: {name} (a.B)"),
                         fp.fingerprint(f"FAIL: {name}_other (a.B)"))
        for blob in ("a1b2c3d4e5" * 4, "abcdefghijklmnopqrst_" * 3, name + "/" + "Q" * 8, name.upper(),
                     "x_y_z_" + "a1b2c3d4e5" * 4):
            with self.subTest(blob=blob):
                self.assertEqual(fp.sanitize(blob), "[redacted]")
                self.assertNotIn(blob, fp.sanitize(f"FAIL: test_a ({blob})"))
        token = "m7k2p9v4q1_b8x3n6c9r2_d5w8j1h4t7_f2y5s8u1z4"
        self.assertEqual(fp.sanitize(f"error: {token}"), "error: [redacted]")
        for line in (f"ERROR: {token}", f"FAIL: {token} (bad input)", f"ERROR: {token} (a.B.test_other)"):
            with self.subTest(line=line):
                self.assertNotIn(token, fp.title(line))
                self.assertNotIn(token, fp.excerpt(line))
        self.assertNotIn(token, fp.sanitize(f"ERROR: {token} (a.B)"))
        self.assertNotIn("test_" + token, fp.sanitize(f"ERROR: test_{token} (a.B)"))
        self.assertEqual(fp.fingerprint(f"ERROR: {token} (a.B)"),
                         fp.fingerprint(f"ERROR: {token.replace('m7', 'm8')} (a.B)"))
        self.assertNotIn(token, fp.sanitize(f"FAIL: test_a (a.B.test_a) {token}"))

    def test_quoted_json_keys_are_redacted(self):
        for line, secret in (('{"password": "hunter two"}', "hunter"),
                             ("{'api_key': 'abc def'}", "abc"),
                             ('"GITHUB_TOKEN":"abc123"', "abc123")):
            self.assertNotIn(secret, fp.sanitize(line), line)

    def test_escaped_quotes_inside_a_quoted_value_are_consumed(self):
        for line, rest in (('password="abc\\"restsecret"', "restsecret"),
                           ("token='abc\\'restsecret' end", "restsecret"),
                           ('{"api_key": "x\\"restsecret y"}', "restsecret")):
            self.assertNotIn(rest, fp.sanitize(line), line)

    def test_title_fallback_ignores_blank_timestamped_lines(self):
        log = ("lint\tstep\tbad input A\nlint\tstep\t2026-12-17T10:00:00.1Z \n"
               "lint\tstep\t##[error]Process completed with exit code 1.\n")
        self.assertTrue(fp.title(log).endswith("bad input A"), fp.title(log))

    def test_title_does_not_leak_a_quoted_secret_from_the_fallback_line(self):
        log = 'lint\tstep\t{"password": "hunter2"}\nlint\tstep\t##[error]Process completed with exit code 1.\n'
        self.assertNotIn("hunter2", fp.title(log))

    def test_private_key_block_is_cut(self):
        out = fp.sanitize("-----BEGIN RSA PRIVATE KEY----- MIIE...")
        self.assertEqual(out, "[redacted]")

    def test_mentions_and_fences_neutralized(self):
        out = fp.sanitize("ping @octocat ``` break out")
        self.assertNotIn("@octocat", out)
        self.assertNotIn("```", out)

    def test_excerpt_is_at_most_50_lines_and_capped_width(self):
        log = "\n".join(f"error number {i} " + "y" * 500 for i in range(200))
        ex = fp.excerpt(log).splitlines()
        self.assertEqual(len(ex), 50)
        self.assertTrue(all(len(x) <= fp.MAX_LINE for x in ex))

    def test_body_contains_marker_and_no_raw_mention(self):
        b = fp.body("abc123", "https://x/run/1", "f" * 40, ["j"], "error: @evil ```\n")
        self.assertIn("<!-- build-failure-fingerprint: abc123 -->", b)
        self.assertNotIn("@evil", b)
        self.assertEqual(b.count("```"), 2)

    def test_title_is_sanitized(self):
        self.assertNotIn("@evil", fp.title("error: @evil did it"))


class RateLimit(unittest.TestCase):
    NOW = datetime.datetime(2026, 12, 17, 12, 0, tzinfo=datetime.timezone.utc)

    def test_fifth_new_issue_allowed_sixth_not(self):
        recent = ["2026-12-17T10:00:00Z"] * 4
        self.assertTrue(fp.may_open_new(recent, self.NOW))
        self.assertFalse(fp.may_open_new(recent + ["2026-12-17T11:00:00Z"], self.NOW))

    def test_old_issues_do_not_count(self):
        old = ["2026-12-16T11:59:00Z"] * 9
        self.assertTrue(fp.may_open_new(old, self.NOW))


class IssueDedupTests(unittest.TestCase):
    def test_existing_closed_issue_is_reopened_and_commented_once(self):
        repo = "example/project"
        url = "https://example.invalid/runs/42"
        sha = "0123456789abcdef"
        info = {"url": url, "headSha": sha, "jobs": [
            {"name": "build", "conclusion": "failure"},
            {"name": "lint", "conclusion": "success"},
        ]}
        marker = fp.fingerprint(LOG_A, ["build"])
        issues = "\n".join(json.dumps(issue) for issue in (
            {"number": 7, "state": "open", "body": None},
            {"number": 8, "state": "closed", "body": f"<!-- {fp.MARKER}: {marker} -->"},
        ))
        expected_writes = [
            ["issue", "reopen", "8", "-R", repo],
            ["issue", "comment", "8", "-R", repo,
             "--body", f"Same failure again: run {url} at `{sha[:12]}`."],
        ]
        for dry in (False, True):
            with self.subTest(dry=dry), patch.object(
                fp, "_gh", side_effect=[json.dumps(info), LOG_A, issues, "", ""],
            ) as gh:
                self.assertEqual(fp.run(repo, 42, dry), 0)
                reads_and_writes = [call.args[0] for call in gh.call_args_list]
                self.assertEqual(reads_and_writes[2][:3], [
                    "api", "--paginate", f"repos/{repo}/issues?labels={fp.LABEL}&state=all&per_page=100",
                ])
                self.assertEqual(reads_and_writes[3:], [] if dry else expected_writes)


if __name__ == "__main__":
    unittest.main()
