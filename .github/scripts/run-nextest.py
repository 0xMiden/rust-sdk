"""Run nextest and list failed and flaky tests in GitHub Actions."""

import html
import os
from pathlib import Path
import subprocess
import sys
import xml.etree.ElementTree as ET


def report_results(report):
    cases = ET.parse(report).findall("testsuite/testcase")
    if not any(case.find("skipped") is None for case in cases):
        print("::error::The nextest report contains no executed tests.")
        return 1

    failures = []
    flaky = []
    for case in cases:
        name = f"{case.attrib['classname']} {case.attrib['name']}"
        if case.find("failure") is not None or case.find("error") is not None:
            failures.append(name)
        elif case.find("flakyFailure") is not None or case.find("flakyError") is not None:
            flaky.append(name)

    for names, level, title in [
        (failures, "error", "Failed tests"),
        (flaky, "warning", "Flaky tests that passed on retry"),
    ]:
        if not names:
            continue
        for name in names:
            message = name.replace("%", "%25").replace("\r", "%0D").replace("\n", "%0A")
            print(f"::{level} title={title}::{message}")
        if summary := os.getenv("GITHUB_STEP_SUMMARY"):
            with open(summary, "a", encoding="utf-8") as output:
                print(f"### {title} ({len(names)})\n", file=output)
                for name in names:
                    print(f"- <code>{html.escape(name)}</code>", file=output)
                print(file=output)

    return int(bool(failures))


def main():
    # A Make target can run nextest more than once. A build failure must not reuse a previous report.
    report = Path(os.getenv("CARGO_TARGET_DIR", "target")) / "nextest/ci/junit.xml"
    report.unlink(missing_ok=True)
    result = subprocess.run(["cargo", "nextest", "run", "--profile", "ci", *sys.argv[1:]])
    if not report.is_file():
        print("::error::Nextest did not produce a JUnit report. See the command output above.")
        return result.returncode or 1

    status = report_results(report)
    return result.returncode or status


if __name__ == "__main__":
    sys.exit(main())
