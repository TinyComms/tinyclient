#!/usr/bin/env python3
"""Names the tests that failed and then passed on a retry, from nextest's JUnit report.

  flaky-tests.py <junit.xml>

The `ci` profile retries (.config/nextest.toml), and a test that passes on a retry leaves the job
green. This puts each one on the run's page as a warning and in the job summary, so a test that
fails now and then is seen the first time, not when it reaches someone. It never fails the job.
"""
import os
import sys
import xml.etree.ElementTree as ET


def flaky(root):
    return sorted({"%s %s" % (case.get("classname"), case.get("name"))
                   for case in root.iter("testcase") if case.find("flakyFailure") is not None})


def main(argv):
    if len(argv) != 2 or not os.path.isfile(argv[1]):
        print("::notice title=flaky tests::no JUnit report at %s, so nothing was checked" % " ".join(argv[1:]))
        return 0
    names = flaky(ET.parse(argv[1]).getroot())
    for name in names:
        print("::warning title=flaky test::%s failed and then passed on a retry" % name)
    text = "### Flaky tests\n\n" + ("\n".join("- `%s`" % n for n in names) if names else "None needed a retry.") + "\n"
    print(text)
    if os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(os.environ["GITHUB_STEP_SUMMARY"], "a", encoding="utf-8") as f:
            f.write(text)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
