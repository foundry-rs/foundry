import importlib.util
import pathlib
import tempfile
import unittest


SCRIPT = pathlib.Path(__file__).parents[1] / "check-release-features.py"
SPEC = importlib.util.spec_from_file_location("check_release_features", SCRIPT)
MODULE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MODULE)


def check(release, docker, makefile):
    with tempfile.TemporaryDirectory() as tmp:
        root = pathlib.Path(tmp)
        (root / ".github/workflows").mkdir(parents=True)
        (root / ".github/workflows/release.yml").write_text(f"env:\n  RUST_FEATURES: {release}\n")
        (root / ".github/workflows/docker-publish.yml").write_text(
            f"env:\n  RUST_FEATURES: {docker}\n"
        )
        (root / "Makefile").write_text(makefile)
        return MODULE.check(root)


MAKEFILE = """\
ifeq ($(OS),Windows_NT)
    FEATURES ?= {windows}
else
    FEATURES ?= {unix}
endif
"""


class CheckReleaseFeaturesTest(unittest.TestCase):
    def test_matching_lists_pass_in_any_order(self):
        makefile = MAKEFILE.format(windows="b a", unix="jemalloc a b")
        self.assertEqual(check("a,b", "b,a", makefile), [])

    def test_every_makefile_line_is_checked(self):
        cases = (("a b", "jemalloc a", "Makefile:"), ("a", "jemalloc a b", "(Windows)"))
        for windows, unix, name in cases:
            errors = check("a,b", "a,b", MAKEFILE.format(windows=windows, unix=unix))
            self.assertEqual(len(errors), 1)
            self.assertIn(name, errors[0])
            self.assertIn("missing ['b']", errors[0])

    def test_jemalloc_is_only_allowed_on_the_unix_makefile_line(self):
        windows_jemalloc = MAKEFILE.format(windows="jemalloc a", unix="jemalloc a")
        self.assertIn("(Windows)", check("a", "a", windows_jemalloc)[0])
        makefile = MAKEFILE.format(windows="a", unix="jemalloc a")
        self.assertIn("extra ['jemalloc']", check("a", "a,jemalloc", makefile)[0])

    def test_trailing_comments_are_not_features(self):
        makefile = MAKEFILE.format(
            windows="a # Release defaults.", unix="jemalloc a # Release defaults."
        )
        self.assertEqual(check("a # Release defaults.", "a", makefile), [])

    def test_inverted_platform_guard_is_caught(self):
        makefile = MAKEFILE.format(windows="a", unix="jemalloc a").replace("ifeq", "ifneq")
        self.assertIn("(Windows)", check("a", "a", makefile)[0])

    def test_repository_lists_match(self):
        self.assertEqual(MODULE.check(), [])


if __name__ == "__main__":
    unittest.main()
