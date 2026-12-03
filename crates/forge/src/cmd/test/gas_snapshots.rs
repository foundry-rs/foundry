//! Comparison and persistence of gas snapshot groups produced by Forge tests.

use super::{ProjectPathsAwareFilter, TestArgs, TestOutcome};
use eyre::{Context, Result, bail};
use file_id::{FileId, get_file_id};
use foundry_common::fs;
use foundry_config::Config;
use itertools::Itertools;
use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    fmt::Write as _,
    fs::File,
    io::{ErrorKind, Read, Seek, Write},
    path::{Path, PathBuf},
};
use tempfile::{TempDir, TempPath};
use yansi::Paint;

#[cfg(unix)]
use rustix::fs::{AtFlags, Mode, OFlags, linkat, mkdirat, openat, renameat, unlinkat};
#[cfg(unix)]
use std::{
    fs::Permissions,
    os::unix::fs::{MetadataExt, PermissionsExt},
};

#[cfg(target_os = "macos")]
use rustix::fs::{Access, CWD, accessat};
#[cfg(target_os = "macos")]
use std::process::Command;

type Snapshots = BTreeMap<String, String>;
pub(super) type GasSnapshots = BTreeMap<String, Snapshots>;
type SnapshotDestinations = BTreeMap<String, (FileId, bool)>;

impl TestArgs {
    /// Collects one network pass. Multi-pass runs check the baselines after all tests finish.
    pub(super) fn collect_gas_snapshots(
        &self,
        config: &Config,
        outcome: &TestOutcome,
        is_multi_pass: bool,
    ) -> Result<GasSnapshots> {
        let mut groups = GasSnapshots::new();
        for (_, result) in outcome.tests() {
            for (group, snapshots) in &result.gas_snapshots {
                groups
                    .entry(group.clone())
                    .or_default()
                    .extend(snapshots.iter().map(|(key, value)| (key.clone(), value.clone())));
            }
        }
        if !is_multi_pass && self.gas_snapshot_check.unwrap_or(config.gas_snapshot_check) {
            check_gas_snapshots(&config.snapshots, std::slice::from_ref(&groups))?;
        }

        Ok(groups)
    }

    /// Checks all network passes before writing any shared destination.
    pub(super) fn write_gas_snapshots(
        &self,
        config: &Config,
        filter: &ProjectPathsAwareFilter,
        outcome: &TestOutcome,
        mut passes: Vec<GasSnapshots>,
    ) -> Result<()> {
        let check = self.gas_snapshot_check.unwrap_or(config.gas_snapshot_check);
        let emit = self.gas_snapshot_emit.unwrap_or(config.gas_snapshot_emit);
        // A configured path such as `artifacts/../snapshots` must be traversable before lookup.
        if emit
            && passes.len() > 1
            && let Some(prefix) = config.snapshots.ancestors().find(|path| path.ends_with(".."))
            && passes.iter().any(|groups| !groups.is_empty())
        {
            fs::create_dir_all(prefix)?;
        }
        if check && passes.len() > 1 {
            check_gas_snapshots(&config.snapshots, &passes)?;
        }
        if !emit {
            return Ok(());
        }
        let groups = if passes.len() == 1 {
            passes.pop().unwrap()
        } else {
            merge_gas_snapshots(&config.snapshots, passes, check)?
        };
        let filtered = !filter.is_empty()
            || filter.rerun_failures().is_some()
            || self.build.skip.is_some()
            || filter.has_selection_override
            || (self.fail_fast && outcome.failures().next().is_some());
        for (group, snapshots) in groups {
            let path = config.snapshots.join(format!("{group}.json"));
            fs::create_dir_all(path.parent().unwrap_or(&config.snapshots))?;
            write_group(&path, snapshots, filtered)
                .wrap_err_with(|| format!("failed to update snapshot {}", path.display()))?;
        }
        Ok(())
    }
}

fn check_gas_snapshots(dir: &Path, passes: &[GasSnapshots]) -> Result<()> {
    let mut output = String::new();
    for (group, snapshots) in passes.iter().flatten() {
        let path = dir.join(format!("{group}.json"));
        if path.try_exists()? {
            let previous: Snapshots = serde_json::from_slice(&fs::locked_read(&path)?)
                .wrap_err_with(|| format!("failed to parse snapshot {}", path.display()))?;
            let differences = snapshots.iter().filter_map(|(key, value)| {
                let old = previous.get(key)?;
                (old != value).then_some((key, old, value))
            });
            for (index, (key, old, value)) in differences.enumerate() {
                if index == 0 {
                    let title = format_args!("\n[{group}] Failed to match snapshots:");
                    writeln!(output, "{}", title.red().bold())?;
                }
                writeln!(output, "{}", format_args!("- [{key}] {old} → {value}").red())?;
            }
        }
    }
    if !output.is_empty() {
        sh_eprintln!("{output}")?;
        bail!("Snapshots differ from previous run");
    }
    Ok(())
}

fn write_group(path: &Path, mut snapshots: Snapshots, filtered: bool) -> Result<()> {
    let parent = path.parent().expect("snapshot file has a parent");
    let mut options = File::options();
    options.read(filtered).write(true);
    let mut file = match options.open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            // Follow a dangling file symlink just as opening its target for creation would.
            if let Ok(target) = path.read_link() {
                return write_group(&parent.join(target), snapshots, filtered);
            }
            if publish_group(parent, path, &serde_json::to_vec_pretty(&snapshots)?)? {
                return Ok(());
            }
            options.open(path)?
        }
        Err(err) => return Err(err.into()),
    };

    // Use the same handle for the entire update so aliases and concurrent Forge processes
    // synchronize on the snapshot itself.
    file.lock()?;
    if filtered {
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let mut previous = serde_json::from_slice::<Snapshots>(&bytes)?;
        previous.extend(snapshots);
        snapshots = previous;
        file.rewind()?;
    }
    let bytes = serde_json::to_vec_pretty(&snapshots)?;
    file.write_all(&bytes)?;
    file.set_len(bytes.len() as u64)?;
    Ok(())
}

/// Publishes a complete first baseline before other processes can read it.
fn publish_group(parent: &Path, path: &Path, bytes: &[u8]) -> Result<bool> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(".gas-snapshot-");
    #[cfg(unix)]
    builder.permissions(Permissions::from_mode(0o666));
    let mut temp = match builder.tempfile_in(parent) {
        #[cfg(unix)]
        Err(err) if err.kind() == ErrorKind::InvalidFilename => {
            return publish_group_at(parent, path, bytes);
        }
        result => result?,
    };
    temp.write_all(bytes)?;
    Ok(match temp.persist_noclobber(path) {
        // Without no-replace rename or hard links, fall back to a plain rename.
        Err(err) if err.error.kind() == ErrorKind::Unsupported => {
            err.file.persist(path)?;
            true
        }
        Ok(_) => true,
        Err(err) if err.error.kind() == ErrorKind::AlreadyExists => false,
        Err(err) => return Err(err.error.into()),
    })
}

/// Creates and publishes the staging file relative to its directory when its full path is too long.
#[cfg(unix)]
fn publish_group_at(parent: &Path, path: &Path, bytes: &[u8]) -> Result<bool> {
    let dir = fs::open(parent)?;
    let target = path.file_name().expect("snapshot file has a name");
    let (mut file, scratch) = tempfile::Builder::new()
        .prefix(".gas-snapshot-")
        .disable_cleanup(true)
        .make_in(parent, |candidate| {
            let flags = OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::CLOEXEC;
            let mode = Mode::from_raw_mode(0o666);
            Ok(File::from(openat(&dir, candidate.file_name().unwrap(), flags, mode)?))
        })?
        .into_parts();
    // Cleanup also needs the directory handle because the absolute path exceeds PATH_MAX.
    let name = scratch.file_name().unwrap();
    let mut renamed = false;
    let published = file.write_all(bytes).and_then(|()| {
        match linkat(&dir, name, &dir, target, AtFlags::empty()) {
            Ok(()) => Ok(true),
            Err(rustix::io::Errno::EXIST) => Ok(false),
            Err(err) if std::io::Error::from(err).kind() == ErrorKind::Unsupported => {
                renameat(&dir, name, &dir, target)?;
                renamed = true;
                Ok(true)
            }
            Err(err) => Err(err.into()),
        }
    });
    if !renamed {
        unlinkat(&dir, name, AtFlags::empty())?;
    }
    Ok(published?)
}

/// Resolves group spellings against a consistent view of concurrently published snapshots.
fn snapshot_destinations<'a>(
    dir: &Path,
    names: impl Iterator<Item = &'a String>,
) -> Result<SnapshotDestinations> {
    let (mut destinations, mut missing) = probe_snapshot_destinations(dir, names.unique())?;
    while let Some(path) = missing.pop_first() {
        if path.try_exists()? {
            // A file or parent appeared during lookup. Resolve all aliases against the new prefix.
            (destinations, missing) = probe_snapshot_destinations(dir, destinations.keys())?;
        }
    }
    Ok(destinations)
}

/// Records the first missing component of each path so the caller can validate its probe IDs.
fn probe_snapshot_destinations<'a>(
    dir: &Path,
    names: impl Iterator<Item = &'a String>,
) -> Result<(SnapshotDestinations, BTreeSet<PathBuf>)> {
    let mut missing = BTreeSet::new();
    let mut paths = Vec::new();
    let mut other_extensions = BTreeSet::new();
    for group in names {
        let dest = snapshot_destination(dir.join(format!("{group}.json")))?;
        if let Some(first) = dest.tail.iter().next() {
            missing.insert(dest.prefix.join(first));
            // A dangling link may resolve to a filename with a different extension.
            if dest.tail.extension().is_none_or(|ext| ext != "json") {
                other_extensions.insert(dest.id);
            }
        }
        paths.push((group, dest));
    }

    let mut destinations = BTreeMap::new();
    let mut probes = BTreeMap::new();
    for (group, SnapshotDestination { id, prefix, tail, dangling }) in paths {
        let id = if tail.as_os_str().is_empty() {
            id
        } else {
            // Probe on the destination filesystem before writing any baseline.
            let probe = match probes.entry(id) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    entry.insert(SnapshotProbe::new(&prefix, !other_extensions.contains(&id))?)
                }
            };
            probe.file_id(&prefix, &tail)?
        };
        destinations.insert(group.clone(), (id, dangling));
    }
    Ok((destinations, missing))
}

/// Merges cross-network snapshots by destination, retaining the first group name for diagnostics.
fn merge_gas_snapshots(dir: &Path, passes: Vec<GasSnapshots>, check: bool) -> Result<GasSnapshots> {
    let destinations = snapshot_destinations(dir, passes.iter().flat_map(BTreeMap::keys))?;
    let mut groups = BTreeMap::new();
    for (pass_index, pass) in passes.into_iter().enumerate() {
        for (group, snapshots) in pass {
            let (id, dangling) = destinations[&group];
            let (first_group, writer, records) = groups.entry(id).or_insert_with(|| {
                (group.clone(), None, Vec::<(usize, BTreeMap<String, String>)>::new())
            });
            // A directly named target can create its missing parent directories on first write.
            if writer.is_none() && !dangling {
                *writer = Some(group);
            }
            if check {
                // Compare every spelling from earlier passes before any value is overwritten.
                for (_, previous) in records.iter().take_while(|(index, _)| *index != pass_index) {
                    for (name, value) in &snapshots {
                        if let Some(old) = previous.get(name)
                            && old != value
                        {
                            bail!(
                                "conflicting gas snapshot [{first_group}][{name}] across networks: {old} and {value}"
                            );
                        }
                    }
                }
            }
            records.push((pass_index, snapshots));
        }
    }
    let mut snapshots = GasSnapshots::new();
    for (first, writer, records) in groups.into_values() {
        // When every spelling goes through a dangling link, create its in-root target parent
        // only after all passes have agreed. Write through the declared group as usual.
        if writer.is_none() {
            let target = snapshot_destination(dir.join(format!("{first}.json")))?;
            if let Some(parent) = target.tail.parent().filter(|path| !path.as_os_str().is_empty()) {
                let parent = fs::canonicalize_path(&target.prefix)?.join(parent);
                let root = snapshot_destination(dir.to_path_buf())?;
                let root = fs::canonicalize_path(root.prefix)?.join(root.tail);
                if parent.starts_with(root) {
                    fs::create_dir_all(parent)?;
                }
            }
        }
        snapshots.insert(
            writer.unwrap_or(first),
            records.into_iter().flat_map(|(_, snapshots)| snapshots).collect(),
        );
    }
    Ok(snapshots)
}

/// Temporary counterparts for missing snapshot paths beneath one existing directory.
enum SnapshotProbe {
    Directory(TempDir),
    #[cfg(unix)]
    ExactNames(Vec<(PathBuf, std::fs::File, FileId)>),
    Files {
        markers: Vec<(TempPath, FileId)>,
        json_names: bool,
    },
}

impl SnapshotProbe {
    fn new(dir: &Path, json_names: bool) -> Result<Self> {
        // A dangling link may leave room for fewer than four characters at PATH_MAX.
        let mut len = 4;
        let probe = loop {
            match tempfile::Builder::new().prefix("").rand_bytes(len).tempdir_in(dir) {
                Err(err) if err.kind() == std::io::ErrorKind::InvalidFilename && len > 1 => {
                    len -= 1
                }
                result => break result,
            }
        };
        #[cfg(target_os = "macos")]
        let (created_directory, probe) = (probe.is_ok(), probe.and_then(Self::usable_directory));
        match probe {
            Ok(probe) => Ok(Self::Directory(probe)),
            Err(err)
                if err.kind() == std::io::ErrorKind::PermissionDenied
                    || (len < 4 && err.kind() == std::io::ErrorKind::AlreadyExists) =>
            {
                #[cfg(target_os = "macos")]
                if created_directory || !json_names {
                    // Local macOS volumes apply filename comparison rules volume-wide. Keep the
                    // original leaf names when the output directory cannot host the probe.
                    let device = std::fs::metadata(dir)?.dev();
                    let temp = std::env::temp_dir();
                    for parent in dir.ancestors().skip(1).chain([temp.as_path()]) {
                        if std::fs::metadata(parent).is_ok_and(|metadata| metadata.dev() == device)
                            && let Ok(probe) =
                                TempDir::new_in(parent).and_then(Self::usable_directory)
                        {
                            return Ok(Self::Directory(probe));
                        }
                    }
                }
                Ok(Self::Files { markers: Vec::new(), json_names })
            }
            Err(err) => Err(err.into()),
        }
    }

    #[cfg(target_os = "macos")]
    fn usable_directory(probe: TempDir) -> std::io::Result<TempDir> {
        // Darwin's _DELETE_OK checks the directory itself, independently of its contents.
        const DELETE: Access = Access::from_bits_retain(1 << 12);
        if accessat(CWD, probe.path(), DELETE, AtFlags::EACCESS) == Err(rustix::io::Errno::ACCESS) {
            // Discard the empty probe before falling back. Address its ACL by descriptor.
            let dir = openat(
                CWD,
                probe.path(),
                OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )?;
            let output = Command::new("/bin/chmod")
                .args(["-N", "/dev/fd/0"])
                .stdin(File::from(dir))
                .output()?;
            if !output.status.success() {
                return Err(std::io::Error::other(
                    String::from_utf8_lossy(&output.stderr).into_owned(),
                ));
            }
            std::fs::remove_dir(probe.keep())?;
            return Err(ErrorKind::PermissionDenied.into());
        }
        // Darwin's _READ_OK, _WRITE_OK, _EXECUTE_OK, _APPEND_OK and _RMFILE_OK (sys/unistd.h)
        // allow listing, adding files, searching, creating subdirectories and removing markers.
        const MARKER_ACCESS: Access =
            Access::from_bits_retain((1 << 9) | (1 << 10) | (1 << 11) | (1 << 13) | (1 << 14));
        if let Err(err) = accessat(CWD, probe.path(), MARKER_ACCESS, AtFlags::EACCESS) {
            // Remove the empty directory even if its inherited ACL denies listing it.
            std::fs::remove_dir(probe.keep())?;
            return Err(err.into());
        }
        Ok(probe)
    }

    fn file_id(&mut self, dir: &Path, tail: &Path) -> Result<FileId> {
        let result = self.probe_file_id(dir, tail);
        #[cfg(unix)]
        if let Self::Files { markers, json_names: false } = self
            && let Err(err) = &result
            && let Some(err) = err.downcast_ref::<std::io::Error>()
            && err.kind() == std::io::Error::from(rustix::io::Errno::NAMETOOLONG).kind()
        {
            // Retain the inode IDs already assigned to shorter filenames.
            let mut names = Vec::with_capacity(markers.len());
            for (marker, id) in markers.iter() {
                names.push((PathBuf::from(marker.file_stem().unwrap()), fs::open(marker)?, *id));
            }
            *self = Self::ExactNames(names);
            return self.probe_file_id(dir, tail);
        }
        result
    }

    fn probe_file_id(&mut self, dir: &Path, tail: &Path) -> Result<FileId> {
        match self {
            #[cfg(unix)]
            Self::Directory(probe) => {
                // Relative lookups keep the temporary prefix out of the path length limit.
                let mut parent = fs::open(probe.path())?;
                for name in tail.parent().unwrap() {
                    match mkdirat(&parent, name, Mode::RWXU) {
                        Ok(()) | Err(rustix::io::Errno::EXIST) => {}
                        Err(err) => return Err(err.into()),
                    }
                    parent =
                        openat(&parent, name, OFlags::RDONLY | OFlags::DIRECTORY, Mode::empty())?
                            .into();
                }
                let marker = openat(
                    parent,
                    tail.file_name().unwrap(),
                    OFlags::WRONLY | OFlags::CREATE,
                    Mode::RUSR | Mode::WUSR,
                )?;
                let stat = std::fs::File::from(marker).metadata()?;
                Ok(FileId::new_inode(stat.dev(), stat.ino()))
            }
            #[cfg(not(unix))]
            Self::Directory(probe) => {
                let marker = probe.path().join(tail);
                fs::create_dir_all(marker.parent().unwrap())?;
                fs::write(&marker, [])?;
                Ok(get_file_id(marker)?)
            }
            #[cfg(unix)]
            Self::ExactNames(names) => {
                if tail.parent() != Some(Path::new("")) {
                    bail!("cannot create snapshot subdirectories in {}", dir.display());
                }
                let path = dir.join(tail);
                if let Some((_, _, id)) = names.iter().find(|(name, _, _)| name == tail) {
                    return Ok(*id);
                }

                // The marker has a valid empty baseline before it becomes visible. Readers can
                // open it, and read-only permissions prevent a concurrent Forge writer from
                // truncating the marker during the comparison.
                let mut builder = tempfile::Builder::new();
                builder.prefix("").rand_bytes(tail.as_os_str().len().min(6));
                let mut marker = builder.tempfile_in(dir)?;
                std::io::Write::write_all(marker.as_file_mut(), b"{}")?;
                let mut permissions = marker.as_file().metadata()?.permissions();
                permissions.set_readonly(true);
                marker.as_file().set_permissions(permissions)?;
                let id = get_file_id(marker.path())?;
                let mut quarantine = builder.tempfile_in(dir)?.into_temp_path();
                let file = match marker.persist_noclobber(&path) {
                    Ok(file) => file,
                    Err(err) if err.error.kind() == std::io::ErrorKind::AlreadyExists => {
                        // A short random scratch name can coincide with the requested leaf.
                        drop(err);
                        drop(quarantine);
                        return match get_file_id(&path) {
                            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                                self.probe_file_id(dir, tail)
                            }
                            id => Ok(id?),
                        };
                    }
                    Err(err) => return Err(err.into()),
                };

                // Move the entry back to a private name before cleanup. A rename by another
                // writer can replace it while the other spellings are being looked up.
                let matched = names.iter().try_fold(None, |matched, (name, _, previous)| {
                    match get_file_id(dir.join(name)) {
                        Ok(candidate) if candidate == id => Ok(Some(*previous)),
                        Ok(_) => Ok(matched),
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(matched),
                        Err(err) => Err(err),
                    }
                });
                std::fs::rename(&path, &quarantine)?;
                quarantine.disable_cleanup(true);
                let stat = std::fs::symlink_metadata(&quarantine)?;
                if FileId::new_inode(stat.dev(), stat.ino()) != id {
                    if let Err(err) = quarantine.persist_noclobber(&path) {
                        bail!(
                            "snapshot changed during merge; replacement preserved at {}",
                            err.path.display()
                        );
                    }
                    bail!("snapshot changed during merge: {}", path.display());
                }
                quarantine.disable_cleanup(false);
                quarantine.close()?;
                if let Some(previous) = matched? {
                    return Ok(previous);
                }
                // Holding the marker preserves its inode as the identity of this group.
                names.push((tail.to_owned(), file, id));
                Ok(id)
            }
            Self::Files { markers, json_names } => {
                // An existing parent may allow creating files but deny creating subdirectories.
                // Use a random extension per probe so the actual snapshot names stay untouched.
                if tail.parent() != Some(Path::new("")) {
                    bail!("cannot create snapshot subdirectories in {}", dir.display());
                }
                // When every leaf ends in the same literal suffix, replace it with a tag of
                // the same length. Keep the separator so the filesystem compares the full stem.
                let mut prefix = if *json_names { tail.file_stem() } else { tail.file_name() }
                    .unwrap()
                    .to_owned();
                prefix.push(".");
                for (probe, id) in markers.iter() {
                    let mut name = prefix.clone();
                    name.push(probe.extension().unwrap());
                    let candidate = dir.join(name);
                    if candidate.try_exists()? && get_file_id(candidate)? == *id {
                        return Ok(*id);
                    }
                }
                let mut builder = tempfile::Builder::new();
                if *json_names {
                    prefix.push("_");
                    builder.rand_bytes(3);
                }
                let file = builder.prefix(&prefix).tempfile_in(dir)?;
                let id = get_file_id(file.path())?;
                markers.push((file.into_temp_path(), id));
                Ok(id)
            }
        }
    }
}

/// The existing file or directory anchoring a snapshot and its missing path components.
struct SnapshotDestination {
    id: FileId,
    prefix: PathBuf,
    tail: PathBuf,
    dangling: bool,
}

/// Collects missing components while following dangling links anywhere in the path.
fn snapshot_destination(mut path: PathBuf) -> Result<SnapshotDestination> {
    let mut missing = Vec::new();
    let mut dangling = false;
    loop {
        match get_file_id(&path) {
            Ok(id) => {
                let tail = missing.into_iter().rev().collect();
                return Ok(SnapshotDestination { id, prefix: path, tail, dangling });
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                // A missing prefix ending in `..` cannot be traversed through a link target.
                let Some(name) = path.file_name() else { return Err(err.into()) };
                if path.is_symlink() {
                    path = path.with_file_name(fs::read_link(&path)?);
                    dangling = true;
                } else {
                    missing.push(name.to_owned());
                    path.pop();
                }
            }
            Err(err) => return Err(err.into()),
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn shared_group_published_between_passes() {
        for publish_file in [false, true] {
            let dir = TempDir::new().unwrap();
            let parent = dir.path().join("nested");
            let target = parent.join("Shared.json");
            std::os::unix::fs::symlink(&target, dir.path().join("Alias.json")).unwrap();
            let shared = String::from("nested/Shared");
            let alias = String::from("Alias");
            let names = std::iter::once(&shared).chain(std::iter::once_with(|| {
                fs::create_dir(&parent).unwrap();
                if publish_file {
                    fs::write(&target, "{}").unwrap();
                }
                &alias
            }));
            let destinations = snapshot_destinations(dir.path(), names).unwrap();
            assert_eq!(destinations[&shared].0, destinations[&alias].0);
        }
    }

    #[test]
    fn file_only_snapshot_probe_at_name_max() {
        let dir = TempDir::new().unwrap();
        let mut probe = SnapshotProbe::Files { markers: Vec::new(), json_names: false };
        let json = format!("{}.json", "a".repeat(250));
        let other = "b".repeat(255);
        let names = [Path::new(&json), Path::new(&other)];
        let short = Path::new("data");
        let short_id = probe.file_id(dir.path(), short).unwrap();
        let first = probe.file_id(dir.path(), names[0]).unwrap();
        let second = probe.file_id(dir.path(), names[1]).unwrap();
        assert_ne!(first, second);
        for (name, id) in names.into_iter().zip([first, second]) {
            assert_eq!(probe.file_id(dir.path(), name).unwrap(), id);
            assert!(!dir.path().join(name).exists());
        }
        assert_eq!(probe.file_id(dir.path(), short).unwrap(), short_id);

        // Compare a second spelling using the actual directory's case rules.
        let upper = json.to_uppercase();
        fs::write(dir.path().join(&json), b"baseline").unwrap();
        let aliases = dir.path().join(&upper).exists();
        fs::remove_file(dir.path().join(&json)).unwrap();
        assert_eq!(probe.file_id(dir.path(), Path::new(&upper)).unwrap() == first, aliases);
        drop(probe);
        assert_eq!(dir.path().read_dir().unwrap().count(), 0);
    }
}
