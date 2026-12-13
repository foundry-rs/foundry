import json
import os
import pathlib
import subprocess
import tempfile
import unittest


SCRIPT = pathlib.Path(__file__).parents[1] / "compare-nightly.sh"


class CompareNightlyTests(unittest.TestCase):
    def run_compare(self, base, candidate, fail_on_regression="1"):
        with tempfile.TemporaryDirectory() as directory:
            directory = pathlib.Path(directory)
            base_path = directory / "base.json"
            candidate_path = directory / "candidate.json"
            base_path.write_text(json.dumps(base))
            candidate_path.write_text(json.dumps(candidate))
            return subprocess.run(
                ["bash", str(SCRIPT), str(base_path), str(candidate_path)],
                env={**os.environ, "FAIL_ON_REGRESSION": fail_on_regression},
                capture_output=True,
                text=True,
                check=False,
            )

    def test_reports_zero_baseline_and_continues_to_the_next_row(self):
        result = self.run_compare({"a": 0, "b": 10}, {"a": 1, "b": {"mean": 10.1}})

        self.assertEqual(result.returncode, 1)
        self.assertIn("| `a` | 0 | 1 | ⚠️ Invalid timing |", result.stdout)
        self.assertIn("| `b` | 10.00s | 10.10s |", result.stdout)
        self.assertEqual(result.stderr, "")

    def test_reports_a_nonfinite_new_timing_in_advisory_mode(self):
        result = self.run_compare({}, {"new": {"mean": float("inf")}}, "0")

        self.assertEqual(result.returncode, 0)
        self.assertIn("| `new` | N/A | inf | ⚠️ Invalid timing |", result.stdout)
        self.assertEqual(result.stderr, "")

    def test_reports_a_null_baseline_as_invalid(self):
        result = self.run_compare({"bench": {"mean": None}}, {"bench": {"mean": 1}})

        self.assertEqual(result.returncode, 1)
        self.assertIn("| `bench` | N/A | 1 | ⚠️ Invalid timing |", result.stdout)
        self.assertEqual(result.stderr, "")

    def test_reports_a_null_candidate_without_a_baseline_in_advisory_mode(self):
        result = self.run_compare({}, {"bench": {"mean": None}}, "0")

        self.assertEqual(result.returncode, 0)
        self.assertIn("| `bench` | N/A | N/A | ⚠️ Invalid timing |", result.stdout)
        self.assertEqual(result.stderr, "")
