import json
import pathlib
import subprocess
import tempfile
import unittest


SCRIPT = pathlib.Path(__file__).parents[1] / "compare-benchmark-thresholds.py"


class CompareBenchmarkThresholdsTests(unittest.TestCase):
    def run_compare(self, base, candidate, rules, candidate_exists=True):
        with tempfile.TemporaryDirectory() as directory:
            directory = pathlib.Path(directory)
            base_path = directory / "base.json"
            candidate_path = directory / "candidate.json"
            base_path.write_text(json.dumps(base))
            if candidate_exists:
                candidate_path.write_text(json.dumps(candidate))
            config_path = directory / "thresholds.json"
            config_path.write_text(json.dumps({
                "schema_version": 1,
                "kind": "foundry-nightly-benchmark-thresholds",
                "benchmarks": rules,
            }))
            return subprocess.run(
                ["python3", str(SCRIPT), str(base_path), str(candidate_path), str(config_path)],
                text=True,
                capture_output=True,
                check=False,
            )

    @staticmethod
    def rule(warning, regression, alert=True):
        return {"warning_percent": warning, "regression_percent": regression, "alert": alert}

    def test_keys_use_different_thresholds_and_warning_does_not_alert(self):
        result = self.run_compare(
            {"strict": 100, "loose": 100}, {"strict": 103, "loose": 103},
            {"strict": self.rule(1, 2), "loose": self.rule(5, 10)},
        )
        self.assertEqual(result.returncode, 1)
        self.assertIn("+3.00% ❌ Regression", result.stdout)
        self.assertIn("+3.00% ⚪ Within threshold", result.stdout)

        warning = self.run_compare({"key": 100}, {"key": 106}, {"key": self.rule(5, 10)})
        self.assertEqual(warning.returncode, 0)
        self.assertIn("Warning", warning.stdout)

    def test_float_means_at_inclusive_thresholds(self):
        result = self.run_compare(
            {"build": 0.1, "test": 0.2, "fuzz": 0.003},
            {"build": {"mean": 0.102}, "test": 0.21, "fuzz": 0.00285},
            {"build": self.rule(1, 2), "test": self.rule(5, 10), "fuzz": self.rule(5, 10)},
        )
        self.assertEqual(result.returncode, 1)
        self.assertIn("+2.00% ❌ Regression", result.stdout)
        self.assertIn("+5.00% ⚠️ Warning", result.stdout)
        self.assertIn("-5.00% ✅ Improvement", result.stdout)

        # The displayed percentage rounds up, but the actual change is below 2%.
        below = self.run_compare({"build": 0.1}, {"build": 0.101999}, {"build": self.rule(1, 2)})
        self.assertEqual(below.returncode, 0)

    def test_regression_alerts_only_when_runs_do_not_overlap(self):
        rules = {"key": self.rule(1, 2)}
        stable = {"key": {"mean": 100, "times": [96, 98, 100, 102, 104]}}
        # One fast nightly run overlaps the stable runs, but the median nightly run does not.
        slower = self.run_compare(stable, {"key": {"mean": 107, "median": 108, "min": 101}}, rules)
        self.assertEqual(slower.returncode, 1)
        self.assertIn("+7.00% ❌ Regression", slower.stdout)

        overlapping = self.run_compare(stable, {"key": {"mean": 103, "median": 102}}, rules)
        self.assertEqual(overlapping.returncode, 0)
        self.assertIn("+3.00% ⚠️ Inconclusive, runs overlap |", overlapping.stdout)

        # One slow stable run does not hide a nightly side that is slower on every run.
        outlier = {"key": {"mean": 106, "times": [100, 100, 100, 100, 130]}}
        uniform = self.run_compare(outlier, {"key": {"mean": 118, "median": 118}}, rules)
        self.assertEqual(uniform.returncode, 1)
        self.assertIn("+11.32% ❌ Regression", uniform.stdout)

    def test_advisory_and_uncalibrated_never_alert(self):
        advisory = self.run_compare(
            {"coverage": 100}, {"coverage": 120}, {"coverage": self.rule(5, 10, False)}
        )
        self.assertEqual(advisory.returncode, 0)
        self.assertIn("Regression (advisory)", advisory.stdout)

        uncalibrated = self.run_compare({"symbolic": 1}, {"symbolic": 2}, {})
        self.assertEqual(uncalibrated.returncode, 0)
        self.assertIn("Uncalibrated", uncalibrated.stdout)

    def test_missing_results_are_execution_errors(self):
        rules = {
            "alerting": self.rule(5, 10),
            "advisory": self.rule(5, 10, False),
        }
        missing_nightly = self.run_compare({"alerting": 1, "advisory": 1}, {}, rules)
        self.assertEqual(missing_nightly.returncode, 2)
        self.assertIn("⚠️ Incomplete benchmark", missing_nightly.stdout)

        missing_nightly_file = self.run_compare({"alerting": 1}, {}, rules, False)
        self.assertEqual(missing_nightly_file.returncode, 2)
        self.assertIn("⚠️ Incomplete benchmark", missing_nightly_file.stdout)

        missing_baseline = self.run_compare({}, {"alerting": 1}, rules)
        self.assertEqual(missing_baseline.returncode, 2)
        self.assertIn("⚠️ Incomplete benchmark", missing_baseline.stdout)

    def test_calibrated_key_missing_from_both_results_is_an_execution_error(self):
        for alert in (True, False):
            with self.subTest(alert=alert):
                result = self.run_compare(
                    {"complete": 1}, {"complete": 1}, {"missing": self.rule(5, 10, alert)}
                )
                self.assertEqual(result.returncode, 2)
                self.assertEqual(result.stderr, "")
                self.assertEqual(result.stdout.splitlines()[4:6], [
                    "| `complete` | 1.00s | 1.00s | +0.00% ⚪ Uncalibrated |",
                    "| `missing` | N/A | N/A | ⚠️ Incomplete benchmark |",
                ])

    def test_malformed_config_and_input_exit_two(self):
        config = self.run_compare({"key": 1}, {"key": 2}, {"key": self.rule(10, 5)})
        self.assertEqual(config.returncode, 2)
        rules = {"key": self.rule(1, 2)}
        bad_mean = self.run_compare({"key": {"mean": 0}}, {"key": 2}, rules)
        self.assertEqual(bad_mean.returncode, 2)
        null_candidate = self.run_compare({"key": 1}, {"key": None}, rules)
        self.assertEqual(null_candidate.returncode, 2)
        null_baseline = self.run_compare({"key": None}, {"key": 1}, rules)
        self.assertEqual(null_baseline.returncode, 2)

if __name__ == "__main__":
    unittest.main()
