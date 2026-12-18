import json
import os
import pathlib
import subprocess
import tempfile
import unittest


SCRIPT = pathlib.Path(__file__).parents[1] / "compare-nightly.sh"
HEADER = "| Benchmark | Stable | Nightly | Change |\n|-----------|--------:|---------:|--------|\n"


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
                env={
                    **os.environ,
                    "BASE_LABEL": "Stable",
                    "CANDIDATE_LABEL": "Nightly",
                    "FAIL_ON_REGRESSION": fail_on_regression,
                    "REPORT_TITLE": "",
                },
                capture_output=True,
                text=True,
                check=False,
            )

    def assert_report(self, result, returncode, rows):
        self.assertEqual(result.stderr, "")
        self.assertEqual(result.stdout, HEADER + "".join(row + "\n" for row in rows))
        self.assertEqual(result.returncode, returncode)

    def test_reports_zero_baseline_and_continues_to_the_next_row(self):
        result = self.run_compare({"a": 0, "b": 10, "c": -1}, {"a": 1, "b": {"mean": 10}, "c": 1})

        self.assert_report(result, 1, [
            "| `a` | 0 | 1.00s | ⚠️ Invalid timing |",
            "| `b` | 10.00s | 10.00s | 0.00% ⚪ |",
            "| `c` | -1 | 1.00s | ⚠️ Invalid timing |",
        ])

    def test_missing_and_slower_timings_fail_but_new_timings_do_not(self):
        cases = [
            ({"gone": 1}, {}, 1, "| `gone` | 1.00s | N/A | ⚠️ Missing |"),
            ({}, {"new": 1}, 0, "| `new` | N/A | 1.00s | 🆕 New |"),
            ({"slow": 1}, {"slow": 1.1}, 1, "| `slow` | 1.00s | 1.10s | +10.00% ❌ |"),
        ]
        for base, candidate, returncode, row in cases:
            with self.subTest(row=row):
                self.assert_report(self.run_compare(base, candidate), returncode, [row])
                self.assert_report(self.run_compare(base, candidate, "0"), 0, [row])

    def test_reports_null_means_on_either_side(self):
        result = self.run_compare(
            {"base": {"mean": None}, "cand": 2},
            {"base": {"mean": 1}, "cand": {"mean": None}},
        )

        self.assert_report(result, 1, [
            "| `base` | null | 1.00s | ⚠️ Invalid timing |",
            "| `cand` | 2.00s | null | ⚠️ Invalid timing |",
        ])

    def test_reports_invalid_new_timings_in_advisory_mode(self):
        result = self.run_compare({}, {"inf": {"mean": float("inf")}, "null": {"mean": None}}, "0")

        self.assert_report(result, 0, [
            "| `inf` | N/A | Infinity | ⚠️ Invalid timing |",
            "| `null` | N/A | null | ⚠️ Invalid timing |",
        ])

    def test_reports_malformed_means_without_crashing(self):
        result = self.run_compare({"bool": True, "empty": {}, "string": "1"}, {"bool": 1, "empty": 1, "string": 1})

        self.assert_report(result, 1, [
            "| `bool` | true | 1.00s | ⚠️ Invalid timing |",
            "| `empty` | null | 1.00s | ⚠️ Invalid timing |",
            "| `string` | \"1\" | 1.00s | ⚠️ Invalid timing |",
        ])


if __name__ == "__main__":
    unittest.main()
