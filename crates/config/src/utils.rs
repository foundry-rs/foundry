//! Utility functions

use crate::Config;
use alloy_primitives::U256;
use figment::value::Value;
use foundry_compilers::artifacts::remappings::{Remapping, RemappingError};
use serde::{
    Deserialize, Deserializer, Serializer,
    de::{
        DeserializeOwned, Error, IgnoredAny, MapAccess, SeqAccess, Visitor,
        value::SeqAccessDeserializer,
    },
};
use std::{
    fmt, fs,
    io::{self, BufReader},
    marker::PhantomData,
    path::{Path, PathBuf},
    str::FromStr,
};

// TODO: Why do these exist separately from `Config::load`?

/// Loads the config for the current project workspace.
pub fn load_config() -> eyre::Result<Config> {
    load_config_with_root(None)
}

/// Loads the config for the current project workspace or the provided root path.
pub fn load_config_with_root(root: Option<&Path>) -> eyre::Result<Config> {
    let root = match root {
        Some(root) => root,
        None => &find_project_root(None)?,
    };
    Ok(Config::load_with_root(root)?.sanitized())
}

/// Returns the path of the top-level directory of the working git tree.
pub fn find_git_root(relative_to: &Path) -> io::Result<Option<PathBuf>> {
    let root =
        if relative_to.is_absolute() { relative_to } else { &dunce::canonicalize(relative_to)? };
    Ok(root.ancestors().find(|p| p.join(".git").exists()).map(Path::to_path_buf))
}

/// Returns the root path to set for the project root.
///
/// Traverse the dir tree up and look for a `foundry.toml` file starting at the given path or cwd,
/// but only until the root dir of the current repo so that:
///
/// ```text
/// -- foundry.toml
///
/// -- repo
///   |__ .git
///   |__sub
///      |__ [given_path | cwd]
/// ```
///
/// will still detect `repo` as root.
///
/// Returns `repo` or `cwd` if no `foundry.toml` is found in the tree.
///
/// Returns an error if:
/// - `cwd` is `Some` and is not a valid directory;
/// - `cwd` is `None` and the [`std::env::current_dir`] call fails.
pub fn find_project_root(cwd: Option<&Path>) -> io::Result<PathBuf> {
    let cwd = match cwd {
        Some(path) => path,
        None => &std::env::current_dir()?,
    };
    let boundary = find_git_root(cwd)?;
    let found = cwd
        .ancestors()
        // Don't look outside of the git repo if it exists.
        .take_while(|p| boundary.as_ref().is_none_or(|boundary| p.starts_with(boundary)))
        .find(|p| p.join(Config::FILE_NAME).is_file())
        .map(Path::to_path_buf);
    Ok(found.or(boundary).unwrap_or_else(|| cwd.to_path_buf()))
}

/// Returns all [`Remapping`]s contained in the `remappings` str separated by newlines
///
/// # Example
///
/// ```
/// use foundry_config::remappings_from_newline;
/// let remappings: Result<Vec<_>, _> = remappings_from_newline(
///     r#"
///              file-ds-test/=lib/ds-test/
///              file-other/=lib/other/
///          "#,
/// )
/// .collect();
/// ```
pub fn remappings_from_newline(
    remappings: &str,
) -> impl Iterator<Item = Result<Remapping, RemappingError>> + '_ {
    remappings.lines().map(|x| x.trim()).filter(|x| !x.is_empty()).map(Remapping::from_str)
}

/// Returns the remappings from the given var
///
/// Returns `None` if the env var is not set, otherwise all Remappings, See
/// `remappings_from_newline`
pub fn remappings_from_env_var(env_var: &str) -> Option<Result<Vec<Remapping>, RemappingError>> {
    let val = std::env::var(env_var).ok()?;
    Some(remappings_from_newline(&val).collect())
}

/// Converts the `val` into a `figment::Value::Array`
///
/// The values should be separated by commas, surrounding brackets are also supported `[a,b,c]`
pub fn to_array_value(val: &str) -> Result<Value, figment::Error> {
    Ok(val
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect::<Vec<_>>()
        .into())
}

/// Returns a list of _unique_ paths to all folders under `root` that contain a `foundry.toml` file
///
/// This will also resolve symlinks
///
/// # Example
///
/// ```no_run
/// use foundry_config::utils;
/// let dirs = utils::foundry_toml_dirs("./lib");
/// ```
///
/// for following layout this will return
/// `["lib/dep1", "lib/dep2"]`
///
/// ```text
/// lib
/// └── dep1
/// │   ├── foundry.toml
/// └── dep2
///     ├── foundry.toml
/// ```
pub fn foundry_toml_dirs(root: impl AsRef<Path>) -> Vec<PathBuf> {
    walkdir::WalkDir::new(root)
        .max_depth(1)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_dir())
        .filter_map(|entry| dunce::canonicalize(entry.path()).ok())
        .filter(|path| path.join(Config::FILE_NAME).exists())
        .collect()
}

/// A depth-one dependency path and the canonical directory it resolves to.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct FoundryTomlDir {
    /// The canonical directory used to identify the dependency config.
    pub canonical: PathBuf,
    /// The lexical path under the configured dependency directory.
    pub path: PathBuf,
}

/// Returns depth-one dependency entries that resolve to directories containing `foundry.toml`.
pub(crate) fn foundry_toml_dir_entries(root: impl AsRef<Path>) -> Vec<FoundryTomlDir> {
    let mut dirs = walkdir::WalkDir::new(root)
        .max_depth(1)
        .into_iter()
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let canonical = dunce::canonicalize(entry.path()).ok()?;
            (canonical.is_dir() && canonical.join(Config::FILE_NAME).exists())
                .then(|| FoundryTomlDir { path: entry.path().to_path_buf(), canonical })
        })
        .collect::<Vec<_>>();
    dirs.sort_unstable_by(|a, b| a.canonical.cmp(&b.canonical).then_with(|| a.path.cmp(&b.path)));
    dirs.dedup();
    dirs
}

/// Deserialize stringified percent. The value must be between 0 and 100 inclusive.
pub(crate) fn deserialize_stringified_percent<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: Deserializer<'de>,
{
    let num = deserialize_u64_to_u256(deserializer)?;
    let num: u64 = num.try_into().map_err(serde::de::Error::custom)?;
    if num <= 100 {
        num.try_into().map_err(serde::de::Error::custom)
    } else {
        Err(serde::de::Error::custom("percent must be lte 100"))
    }
}

/// Deserialize a `u64` or "max" for `u64::MAX`.
pub(crate) fn deserialize_u64_or_max<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Val {
        Number(u64),
        String(String),
    }

    match Val::deserialize(deserializer)? {
        Val::Number(num) => Ok(num),
        Val::String(s) if s.eq_ignore_ascii_case("max") => Ok(u64::MAX),
        Val::String(s) => s.parse::<u64>().map_err(D::Error::custom),
    }
}

/// Deserialize a `usize` or "max" for `usize::MAX`.
pub(crate) fn deserialize_usize_or_max<'de, D>(deserializer: D) -> Result<usize, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_u64_or_max(deserializer)?.try_into().map_err(D::Error::custom)
}

/// Serialize a `usize` as `"max"` if it equals `usize::MAX`, as a string if it exceeds
/// `i64::MAX` (TOML integer limit), or as a plain number otherwise.
pub(crate) fn serialize_usize_or_max<S>(value: &usize, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    if *value == usize::MAX {
        serializer.serialize_str("max")
    } else if *value > i64::MAX as usize {
        serializer.serialize_str(&value.to_string())
    } else {
        serializer.serialize_u64(*value as u64)
    }
}

/// Deserialize a list. Like the command line, environment variables can also give it as a
/// comma-separated string, or as one value.
pub(crate) fn deserialize_list<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + FromStr<Err: fmt::Display>,
{
    struct List<T>(PhantomData<T>);

    impl<'de, T: Deserialize<'de> + FromStr<Err: fmt::Display>> Visitor<'de> for List<T> {
        type Value = Vec<T>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a sequence")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
            Vec::deserialize(SeqAccessDeserializer::new(seq))
        }

        fn visit_u64<E: Error>(self, value: u64) -> Result<Self::Value, E> {
            self.visit_str(&value.to_string())
        }

        fn visit_str<E: Error>(self, list: &str) -> Result<Self::Value, E> {
            list.split(',')
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(|value| value.parse().map_err(E::custom))
                .collect()
        }
    }

    deserializer.deserialize_any(List(PhantomData))
}

/// Deserialize into `U256` from either a `u64`, a `U256` hex string, or a decimal string.
pub fn deserialize_u64_to_u256<'de, D>(deserializer: D) -> Result<U256, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum NumericValue {
        U64(u64),
        String(String),
        U256(U256),
    }

    match NumericValue::deserialize(deserializer)? {
        NumericValue::U64(n) => Ok(U256::from(n)),
        NumericValue::U256(n) => Ok(n),
        NumericValue::String(s) => parse_u256(&s).map_err(D::Error::custom),
    }
}

/// Deserializes a [`U256`] from an unsigned integer or a decimal or hex string, like its
/// `Deserialize` impl, but rejects strings without digits instead of reading them as zero.
pub fn deserialize_u256<'de, D>(deserializer: D) -> Result<U256, D::Error>
where
    D: Deserializer<'de>,
{
    struct U256Visitor;

    impl Visitor<'_> for U256Visitor {
        type Value = U256;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a decimal or hex integer string")
        }

        fn visit_u64<E: Error>(self, v: u64) -> Result<U256, E> {
            Ok(U256::from(v))
        }

        fn visit_u128<E: Error>(self, v: u128) -> Result<U256, E> {
            Ok(U256::from(v))
        }

        fn visit_str<E: Error>(self, v: &str) -> Result<U256, E> {
            parse_u256(v).map_err(E::custom)
        }
    }

    deserializer.deserialize_any(U256Visitor)
}

/// [`deserialize_u256`] for an optional value.
pub fn deserialize_u256_opt<'de, D>(deserializer: D) -> Result<Option<U256>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    struct Checked(#[serde(deserialize_with = "deserialize_u256")] U256);

    Ok(Option::<Checked>::deserialize(deserializer)?.map(|Checked(n)| n))
}

/// Returns whether `s` is a number without digits, such as `""`, `0x` or `_`, which `ruint`'s
/// `FromStr` reads as zero (<https://github.com/alloy-rs/ruint/issues/348>).
pub fn is_empty_number(s: &str) -> bool {
    let digits = ["0x", "0X", "0o", "0O", "0b", "0B"]
        .iter()
        .find_map(|prefix| s.strip_prefix(prefix))
        .unwrap_or(s);
    digits.bytes().all(|b| b == b'_')
}

/// Parses a [`U256`], rejecting input without digits instead of reading it as zero.
fn parse_u256(s: &str) -> Result<U256, String> {
    if is_empty_number(s) {
        return Err("cannot parse integer from empty string".to_string());
    }
    U256::from_str(s).map_err(|err| err.to_string())
}

/// Serialize `U256` as `u64` if it fits, otherwise as a hex string.
/// If the number fits into a i64, serialize it as number without quotation marks.
/// If the number fits into a u64, serialize it as a stringified number with quotation marks.
/// Otherwise, serialize it as a hex string with quotation marks.
pub fn serialize_u64_or_u256<S>(n: &U256, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    // The TOML specification handles integers as i64 so the number representation is limited to
    // i64. If the number is larger than `i64::MAX` and up to `u64::MAX`, we serialize it as a
    // string to avoid losing precision.
    if let Ok(n_i64) = i64::try_from(*n) {
        serializer.serialize_i64(n_i64)
    } else if let Ok(n_u64) = u64::try_from(*n) {
        serializer.serialize_str(&n_u64.to_string())
    } else {
        serializer.serialize_str(&format!("{n:#x}"))
    }
}

/// Reads the compiler `input` of the build info at `path`, or `None` if the build info leaves it
/// out, as build infos do unless `build_info` is set. A JSON object with neither an `id` nor an
/// `input` is not a build info and fails.
///
/// The read stops after the input, which build infos write before the much larger output.
pub fn read_build_info_input<T: DeserializeOwned>(path: &Path) -> eyre::Result<Option<T>> {
    let mut input = None;
    let reader = BufReader::new(fs::File::open(path)?);
    let read =
        serde_json::Deserializer::from_reader(reader).deserialize_map(BuildInfoInput(&mut input));
    match (input, read) {
        (Some(input), _) => Ok(Some(input)),
        (None, Ok(())) => Ok(None),
        (None, Err(error)) => Err(error.into()),
    }
}

/// Reads the `input` of a build info into `input`.
struct BuildInfoInput<'a, T>(&'a mut Option<T>);

impl<'de, T: Deserialize<'de>> Visitor<'de> for BuildInfoInput<'_, T> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a build info")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let mut id = false;
        while let Some(key) = map.next_key::<String>()? {
            if key == "input" {
                *self.0 = Some(map.next_value()?);
                // An error is the only way to stop the deserializer before the end of the map.
                return Err(A::Error::custom("stopped after the input"));
            }
            id |= key == "id";
            map.next_value::<IgnoredAny>()?;
        }
        if id { Ok(()) } else { Err(A::Error::custom("not a build info")) }
    }
}

/// A value that is there, deserialized without reading it. [`read_build_info_input`] stops after
/// the input, so `read_build_info_input::<Present>` only checks that a build info has one.
pub(crate) struct Present;

impl<'de> Deserialize<'de> for Present {
    fn deserialize<D: Deserializer<'de>>(_deserializer: D) -> Result<Self, D::Error> {
        Ok(Self)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::{FoundryTomlDir, foundry_toml_dir_entries, foundry_toml_dirs};
    use std::{fs, os::unix::fs::symlink};
    use tempfile::tempdir;

    #[test]
    fn finds_physical_foundry_toml_dirs_without_recursing() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("lib");
        let dependency = root.join("dependency");
        let nested = dependency.join("nested");
        fs::create_dir_all(&nested).unwrap();
        fs::write(dependency.join("foundry.toml"), "").unwrap();
        fs::write(nested.join("foundry.toml"), "").unwrap();

        assert_eq!(foundry_toml_dirs(&root), vec![dunce::canonicalize(dependency).unwrap()]);
    }

    #[test]
    fn preserves_sorted_aliases_for_the_same_canonical_dependency() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("lib");
        let dependency = temp.path().join("dependency");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&dependency).unwrap();
        fs::write(dependency.join("foundry.toml"), "").unwrap();
        symlink(&dependency, root.join("z-alias")).unwrap();
        symlink(&dependency, root.join("a-alias")).unwrap();

        let canonical = dunce::canonicalize(dependency).unwrap();
        assert_eq!(
            foundry_toml_dir_entries(&root),
            vec![
                FoundryTomlDir { path: root.join("a-alias"), canonical: canonical.clone() },
                FoundryTomlDir { path: root.join("z-alias"), canonical },
            ]
        );
    }

    #[test]
    fn sorts_distinct_dependencies_by_canonical_path() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("lib");
        let dependency_a = temp.path().join("dependency-a");
        let dependency_z = temp.path().join("dependency-z");
        fs::create_dir_all(&root).unwrap();
        for dependency in [&dependency_z, &dependency_a] {
            fs::create_dir_all(dependency).unwrap();
            fs::write(dependency.join("foundry.toml"), "").unwrap();
        }
        symlink(&dependency_z, root.join("a-alias")).unwrap();
        symlink(&dependency_a, root.join("z-alias")).unwrap();

        let canonical = foundry_toml_dir_entries(&root)
            .into_iter()
            .map(|entry| entry.canonical)
            .collect::<Vec<_>>();
        assert_eq!(
            canonical,
            vec![
                dunce::canonicalize(dependency_a).unwrap(),
                dunce::canonicalize(dependency_z).unwrap(),
            ]
        );
    }

    #[test]
    fn ignores_broken_and_cyclic_symlinks() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("lib");
        fs::create_dir_all(&root).unwrap();
        symlink("missing", root.join("broken")).unwrap();
        symlink("cycle-b", root.join("cycle-a")).unwrap();
        symlink("cycle-a", root.join("cycle-b")).unwrap();

        assert!(foundry_toml_dir_entries(&root).is_empty());
    }
}
