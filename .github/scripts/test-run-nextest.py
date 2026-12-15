"""Check the GitHub Actions output and exit status of the nextest runner."""

from contextlib import redirect_stdout
from io import StringIO
import os
from pathlib import Path
import runpy
import subprocess
import tempfile
import unittest
from unittest.mock import patch


main = runpy.run_path(str(Path(__file__).with_name("run-nextest.py")))["main"]


class RunnerTests(unittest.TestCase):
    def run_case(self, case, exit_code=0):
        with tempfile.TemporaryDirectory() as tmp:
            report = Path(tmp) / "nextest/ci/junit.xml"
            report.parent.mkdir(parents=True)
            summary = Path(tmp) / "summary.md"
            env = {"CARGO_TARGET_DIR": tmp, "GITHUB_STEP_SUMMARY": str(summary)}
            output = StringIO()

            def nextest(command):
                if case is not None:
                    report.write_text(
                        '<testsuites><testsuite><testcase classname="suite" name="delivery">'
                        f"{case}</testcase></testsuite></testsuites>"
                    )
                return subprocess.CompletedProcess(command, exit_code)

            report.write_text("stale report from the previous run")
            with (
                patch.dict(os.environ, env),
                patch("subprocess.run", nextest),
                redirect_stdout(output),
            ):
                status = main()
            return status, output.getvalue(), summary.read_text() if summary.exists() else ""

    def test_success(self):
        self.assertEqual(self.run_case(""), (0, "", ""))

    def test_failure(self):
        status, output, summary = self.run_case("<failure/>", 100)
        self.assertEqual(status, 100)
        self.assertIn("::error title=Failed tests::suite delivery", output)
        self.assertIn("suite delivery", summary)

    def test_retry(self):
        status, output, summary = self.run_case("<flakyFailure/>")
        self.assertEqual(status, 0)
        self.assertIn("::warning", output)
        self.assertIn("suite delivery", summary)

    def test_missing_or_skipped_results(self):
        for case in (None, "<skipped/>"):
            with self.subTest(case=case):
                status, output, _ = self.run_case(case)
                self.assertNotEqual(status, 0)
                self.assertIn("::error", output)


if __name__ == "__main__":
    unittest.main()
