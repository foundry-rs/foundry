//! Helpers for constructing and using [FileFilter]s.

use core::fmt;
use foundry_compilers::FileFilter;
use serde::{Deserialize, Serialize};
use std::{
    convert::Infallible,
    path::{Component, Path, PathBuf},
    str::FromStr,
};

/// A `globset::Glob` that creates its `globset::GlobMatcher` when its created, so it doesn't need
/// to be compiled when the filter functions `TestFilter` functions are called.
#[derive(Clone, Debug)]
pub struct GlobMatcher {
    /// The compiled glob
    pub matcher: globset::GlobMatcher,
}

impl GlobMatcher {
    /// Creates a new `GlobMatcher` from a `globset::Glob`.
    pub fn new(glob: globset::Glob) -> Self {
        Self { matcher: glob.compile_matcher() }
    }

    /// Tests whether the given path matches this pattern or not.
    ///
    /// The glob `./test/*` won't match absolute paths like `test/Contract.sol`, which is common
    /// format here, so we also handle this case here
    pub fn is_match(&self, path: &Path) -> bool {
        if self.matcher.is_match(path) {
            return true;
        }

        if let Some(file_name) = path.file_name().and_then(|n| n.to_str())
            && file_name.contains(self.as_str())
        {
            return true;
        }

        if !path.starts_with("./") && self.as_str().starts_with("./") {
            return self.matcher.is_match(format!("./{}", path.display()));
        }

        if path.is_relative() && Path::new(self.glob().glob()).is_absolute() {
            if let Ok(canonicalized_path) = dunce::canonicalize(path) {
                return self.matcher.is_match(&canonicalized_path);
            }
            return false;
        }

        false
    }

    /// Tests whether the given path matches this pattern, either as is or relative to `root`.
    ///
    /// Source paths are usually absolute, while globs are often written relative to the project
    /// root.
    pub fn is_match_with_root(&self, path: &Path, root: &Path) -> bool {
        self.is_match(path) || path.strip_prefix(root).is_ok_and(|path| self.is_match(path))
    }

    /// Returns the directory, relative to the project root, that contains all files this glob can
    /// match with [`Self::is_match_with_root`].
    ///
    /// Returns `None` if the glob is absolute, starts with a wildcard or is a plain file name,
    /// which matches in any directory.
    pub fn base_dir(&self) -> Option<&Path> {
        let glob = self.as_str().trim_start_matches("./");
        let literal = &glob[..glob.find(['*', '?', '[', '{', '\\']).unwrap_or(glob.len())];
        let (dir, _) = literal.rsplit_once('/')?;
        let dir = Path::new(dir);
        (!dir.as_os_str().is_empty() && dir.is_relative()).then_some(dir)
    }

    /// Returns the `globset::Glob`.
    pub fn glob(&self) -> &globset::Glob {
        self.matcher.glob()
    }

    /// Returns the `Glob` string used to compile this matcher.
    pub fn as_str(&self) -> &str {
        self.glob().glob()
    }
}

impl fmt::Display for GlobMatcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.glob().fmt(f)
    }
}

impl FromStr for GlobMatcher {
    type Err = globset::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        s.parse::<globset::Glob>().map(Self::new)
    }
}

impl From<globset::Glob> for GlobMatcher {
    fn from(glob: globset::Glob) -> Self {
        Self::new(glob)
    }
}

impl Serialize for GlobMatcher {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.glob().glob().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for GlobMatcher {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

impl PartialEq for GlobMatcher {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for GlobMatcher {}

/// Bundles multiple `SkipBuildFilter` into a single `FileFilter`
#[derive(Clone, Debug)]
pub struct SkipBuildFilters {
    /// All provided filters.
    pub matchers: Vec<GlobMatcher>,
    /// Root of the project.
    pub project_root: PathBuf,
}

impl FileFilter for SkipBuildFilters {
    /// Only returns a match if _no_  exclusion filter matches
    fn is_match(&self, file: &Path) -> bool {
        !self.matchers.iter().any(|matcher| matcher.is_match_with_root(file, &self.project_root))
    }
}

impl SkipBuildFilters {
    /// Creates a new `SkipBuildFilters` from multiple `SkipBuildFilter`.
    pub fn new<G: Into<GlobMatcher>>(
        filters: impl IntoIterator<Item = G>,
        project_root: PathBuf,
    ) -> Self {
        let matchers = filters.into_iter().map(|m| m.into()).collect();
        Self { matchers, project_root }
    }
}

/// A filter that excludes matching contracts from the build
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SkipBuildFilter {
    /// Exclude all `.t.sol` contracts
    Tests,
    /// Exclude all `.s.sol` contracts
    Scripts,
    /// Exclude if the file matches
    Custom(String),
}

impl SkipBuildFilter {
    fn new(s: &str) -> Self {
        match s {
            "test" | "tests" => Self::Tests,
            "script" | "scripts" => Self::Scripts,
            s => Self::Custom(s.to_string()),
        }
    }

    /// Returns the pattern to match against a file
    pub const fn file_pattern(&self) -> &str {
        match self {
            Self::Tests => ".t.sol",
            Self::Scripts => ".s.sol",
            Self::Custom(s) => s.as_str(),
        }
    }
}

impl FromStr for SkipBuildFilter {
    type Err = Infallible;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self::new(s))
    }
}

/// Expand globs with a root path.
///
/// A trailing recursive component, like `src/**`, only matches subdirectories. Replace it with its
/// parent so directory-aware consumers cover every descendant without enumerating the tree.
pub fn expand_globs(
    root: &Path,
    patterns: impl IntoIterator<Item = impl AsRef<str>>,
) -> eyre::Result<Vec<PathBuf>> {
    // Keep Windows path prefixes intact so glob can resolve the drive or share.
    let prefix_len = match root.components().next() {
        Some(Component::Prefix(prefix)) => prefix.as_os_str().to_string_lossy().len(),
        _ => 0,
    };
    let root = root.to_string_lossy();
    let (prefix, path) = root.split_at(prefix_len);
    let escaped_root = format!("{prefix}{}", glob::Pattern::escape(path));
    let root = Path::new(&escaped_root);

    let mut expanded = Vec::new();
    for pattern in patterns {
        let mut pattern = Path::new(pattern.as_ref());
        if pattern.ends_with("**") {
            pattern = pattern.parent().unwrap_or_else(|| Path::new(""));
        }
        // Path::join replaces the root when the pattern is absolute.
        for path in glob::glob(&root.join(pattern).to_string_lossy())? {
            expanded.push(path?);
        }
    }
    Ok(expanded)
}

/// Returns whether `file` is contained in `paths`, or lies underneath a directory contained in
/// `paths`.
///
/// Expanded ignore globs can contain directories, e.g. `test/**` yields the directories under
/// `test`, so an ignore check must also match the files below every entry. `base` is used to
/// resolve `file` when it is relative.
pub fn is_ignored_path(file: &Path, paths: &[PathBuf], base: &Path) -> bool {
    let joined = base.join(file);
    paths.iter().any(|path| file.starts_with(path) || joined.starts_with(path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn test_expand_trailing_recursive_glob() {
        let root = tempdir().unwrap();
        let src = root.path().join("src");
        fs::create_dir(&src).unwrap();

        assert_eq!(expand_globs(root.path(), ["src/**"]).unwrap(), vec![src]);
    }

    #[test]
    fn test_expand_globs_with_brackets_in_root() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("project[dev]");
        fs::create_dir_all(root.join("src")).unwrap();
        let root = fs::canonicalize(root).unwrap();
        let src = root.join("src");
        let file = src.join("Generated.sol");
        fs::write(&file, "").unwrap();

        assert_eq!(expand_globs(&root, ["src/**"]).unwrap(), vec![src]);
        assert_eq!(expand_globs(&root, ["src/*.sol"]).unwrap(), vec![file]);
    }

    #[test]
    fn test_expand_absolute_glob() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("project[dev]");
        let file = temp.path().join("Match1.sol");
        fs::write(&file, "").unwrap();
        let pattern = temp.path().join("Match[12].sol");

        assert_eq!(expand_globs(&root, [pattern.to_str().unwrap()]).unwrap(), vec![file]);
    }

    #[test]
    fn test_is_ignored_path() {
        let base = Path::new("/root");
        let ignored = [PathBuf::from("/root/test"), PathBuf::from("/root/src/A.sol")];

        // Exact file matches, absolute and relative.
        assert!(is_ignored_path(Path::new("/root/src/A.sol"), &ignored, base));
        assert!(is_ignored_path(Path::new("src/A.sol"), &ignored, base));

        // Files under an ignored directory.
        assert!(is_ignored_path(Path::new("/root/test/B.t.sol"), &ignored, base));
        assert!(is_ignored_path(Path::new("test/sub/C.t.sol"), &ignored, base));

        // A directory prefix only matches whole path components.
        assert!(!is_ignored_path(Path::new("/root/testOther.sol"), &ignored, base));
        assert!(!is_ignored_path(Path::new("/root/src/B.sol"), &ignored, base));
    }

    #[test]
    fn test_build_filter() {
        let tests = GlobMatcher::from_str(SkipBuildFilter::Tests.file_pattern()).unwrap();
        let scripts = GlobMatcher::from_str(SkipBuildFilter::Scripts.file_pattern()).unwrap();
        let custom = |s| GlobMatcher::from_str(s).unwrap();

        let file = Path::new("A.t.sol");
        assert!(tests.is_match(file));
        assert!(!scripts.is_match(file));
        assert!(custom("A.t").is_match(file));

        let file = Path::new("A.s.sol");
        assert!(!tests.is_match(file));
        assert!(scripts.is_match(file));
        assert!(custom("A.s").is_match(file));

        let file = Path::new("/home/test/Foo.sol");
        assert!(custom("*/test/**").is_match(file));

        let file = Path::new("/home/script/Contract.sol");
        assert!(custom("*/script/**").is_match(file));
    }

    #[test]
    fn can_match_relative_glob_paths() {
        let matcher: GlobMatcher = "./test/*".parse().unwrap();

        // Absolute path that should match the pattern
        assert!(matcher.is_match(Path::new("test/Contract.t.sol")));

        // Relative path that should match the pattern
        assert!(matcher.is_match(Path::new("./test/Contract.t.sol")));
    }

    #[test]
    fn can_match_globs_relative_to_root() {
        let root = Path::new("/home/user/project");
        let matcher: GlobMatcher = "src/**/*.sol".parse().unwrap();

        assert!(!matcher.is_match(Path::new("/home/user/project/src/A.sol")));
        assert!(matcher.is_match_with_root(Path::new("/home/user/project/src/A.sol"), root));
        assert!(matcher.is_match_with_root(Path::new("src/A.sol"), root));
        assert!(!matcher.is_match_with_root(Path::new("/home/user/project/test/A.sol"), root));
        assert!(!matcher.is_match_with_root(Path::new("/home/user/other/src/A.sol"), root));
    }

    #[test]
    fn can_find_the_directory_of_a_glob() {
        for (glob, dir) in [
            ("src/A.sol", Some("src")),
            ("./src/**", Some("src")),
            ("src/hub/*.sol", Some("src/hub")),
            ("src/hub*/A.sol", Some("src")),
            ("src/{hub,spoke}/A.sol", Some("src")),
            ("src/[!a]/A.sol", Some("src")),
            ("A.sol", None),
            ("./A.sol", None),
            ("*/A.sol", None),
            ("**/src/A.sol", None),
            ("{src,lib}/A.sol", None),
            ("/home/user/project/src/A.sol", None),
        ] {
            let matcher = glob.parse::<GlobMatcher>().unwrap();
            assert_eq!(matcher.base_dir(), dir.map(Path::new), "{glob}");
        }
    }

    #[test]
    fn can_match_absolute_glob_paths() {
        let matcher: GlobMatcher = "/home/user/projects/project/test/*".parse().unwrap();

        // Absolute path that should match the pattern
        assert!(matcher.is_match(Path::new("/home/user/projects/project/test/Contract.t.sol")));

        // Absolute path that should not match the pattern
        assert!(!matcher.is_match(Path::new("/home/user/other/project/test/Contract.t.sol")));

        // Relative path that should not match an absolute pattern
        assert!(!matcher.is_match(Path::new("projects/project/test/Contract.t.sol")));
    }
}
