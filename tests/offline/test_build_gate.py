"""Check the aggregate Build gate without running the workflow."""
from pathlib import Path
import subprocess
import unittest

import yaml


class BuildGateTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        workflow = Path(__file__).resolve().parents[2] / ".github/workflows/build.yml"
        cls.jobs = yaml.safe_load(workflow.read_text())["jobs"]
        cls.gate = cls.jobs["build-gate"]

    def test_gate_needs_every_other_job(self):
        self.assertCountEqual(self.gate["needs"], self.jobs.keys() - {"build-gate"})
        self.assertEqual(
            self.gate["if"],
            "${{ always() && (github.event_name != 'pull_request' || !github.event.pull_request.draft) }}",
        )

    def test_gate_rejects_unsuccessful_job_results(self):
        step, = self.gate["steps"]
        expected_env = {
            "CHANGES_RESULT": "${{ needs.changes.result }}",
            "DOCS_ONLY": "${{ needs.changes.outputs.docs_only }}",
            "RUST_RESULT": "${{ needs.rust-and-fixtures.result }}",
            "PYTHON_RESULT": "${{ needs.offline-python.result }}",
            "KERNEL_RESULT": "${{ needs.kernel-modules.result }}",
            "LINT_RESULT": "${{ needs.lint.result }}",
        }
        self.assertEqual(step["env"], expected_env)

        job_vars = ("RUST_RESULT", "PYTHON_RESULT", "KERNEL_RESULT", "LINT_RESULT")
        base_env = {
            "CHANGES_RESULT": "success",
            "DOCS_ONLY": "false",
            "RUST_RESULT": "success",
            "PYTHON_RESULT": "success",
            "KERNEL_RESULT": "success",
            "LINT_RESULT": "success",
        }
        cases = [
            (dict(base_env), 0),
            ({**base_env, "CHANGES_RESULT": "failure"}, 1),
            ({**base_env, "CHANGES_RESULT": "skipped"}, 1),
            ({**base_env, "CHANGES_RESULT": "cancelled"}, 1),
            ({**base_env, "DOCS_ONLY": "true", **{k: "skipped" for k in job_vars}}, 0),
            ({**base_env, "DOCS_ONLY": "true", "CHANGES_RESULT": "failure", **{k: "skipped" for k in job_vars}}, 1),
        ]
        for result in ("failure", "cancelled", "skipped"):
            for var in job_vars:
                cases.append(({**base_env, var: result}, 1))
        for result in ("failure", "cancelled"):
            for var in job_vars:
                cases.append(({**base_env, "DOCS_ONLY": "true", var: result}, 1))

        for env, expected in cases:
            with self.subTest(env=env):
                verdict = subprocess.run(
                    ["/bin/bash", "-c", step["run"]],
                    env=env,
                    capture_output=True, text=True, timeout=5, check=False,
                )
                self.assertEqual(verdict.returncode, expected, verdict.stdout + verdict.stderr)
