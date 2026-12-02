import importlib.util
import os
import unittest
import xml.etree.ElementTree as ET

spec = importlib.util.spec_from_file_location("flaky_tests", os.path.join(os.path.dirname(__file__), "flaky-tests.py"))
flaky_tests = importlib.util.module_from_spec(spec)
spec.loader.exec_module(flaky_tests)

# The shape nextest writes: a retried pass keeps its failed tries as <flakyFailure>, a test that
# never passed has <failure> and <rerunFailure>.
REPORT = """<testsuites><testsuite name="chatd::telegram">
<testcase name="passes" classname="chatd::telegram"/>
<testcase name="passes_second_time" classname="chatd::telegram"><flakyFailure type="test failure"/></testcase>
<testcase name="never_passes" classname="chatd::telegram"><failure/><rerunFailure/></testcase>
</testsuite></testsuites>"""


class Flaky(unittest.TestCase):
    def test_only_a_retried_pass_is_named(self):
        self.assertEqual(flaky_tests.flaky(ET.fromstring(REPORT)), ["chatd::telegram passes_second_time"])


if __name__ == "__main__":
    unittest.main()
