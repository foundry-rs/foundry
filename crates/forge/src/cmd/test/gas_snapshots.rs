//! Comparison and persistence of gas snapshot groups produced by Forge tests.

use super::{ProjectPathsAwareFilter, TestArgs};
use eyre::{Context, Result, bail};
use foundry_common::fs;
use foundry_config::Config;
use std::{
    collections::BTreeMap,
    fs::File,
    io::{ErrorKind, Read, Seek, Write},
    path::Path,
};
use tempfile::NamedTempFile;
use yansi::Paint;

#[cfg(unix)]
use std::{fs::Permissions, os::unix::fs::PermissionsExt};

type Snapshots = BTreeMap<String, String>;

impl TestArgs {
    /// Checks every measured group before emitting any snapshots.
    pub(super) fn check_and_write_gas_snapshots(
        &self,
        config: &Config,
        filter: &ProjectPathsAwareFilter,
        groups: BTreeMap<String, Snapshots>,
    ) -> Result<()> {
        let check = self.gas_snapshot_check.unwrap_or(config.gas_snapshot_check);
        let emit = self.gas_snapshot_emit.unwrap_or(config.gas_snapshot_emit);
        // Hold the directory lock from the first comparison through the last write. Writers that
        // only emit may run together because each group is locked during its update.
        let _lock = if emit { Some(lock_snapshot_dir(&config.snapshots, check)?) } else { None };
        if check {
            let mut differences_found = false;
            for (group, snapshots) in &groups {
                let path = config.snapshots.join(format!("{group}.json"));
                if path.try_exists()? {
                    let previous = serde_json::from_slice(&fs::locked_read(&path)?)
                        .wrap_err_with(|| format!("failed to parse snapshot {}", path.display()))?;
                    differences_found |= differs(group, snapshots, &previous);
                }
            }
            if differences_found {
                sh_eprintln!()?;
                bail!("Snapshots differ from previous run");
            }
        }

        if emit {
            let filtered = !filter.is_empty()
                || filter.rerun_failures().is_some()
                || self.build.skip.is_some()
                || filter.has_env_skip;
            for (group, snapshots) in groups {
                let path = config.snapshots.join(format!("{group}.json"));
                fs::create_dir_all(path.parent().unwrap_or(&config.snapshots))?;
                write_group(&path, snapshots, filtered)
                    .wrap_err_with(|| format!("failed to update snapshot {}", path.display()))?;
            }
        }
        Ok(())
    }
}

fn differs(group: &str, snapshots: &Snapshots, previous: &Snapshots) -> bool {
    let mut differences = snapshots
        .iter()
        .filter_map(|(key, value)| {
            let old = previous.get(key)?;
            (old != value).then_some((key, old, value))
        })
        .peekable();
    if differences.peek().is_none() {
        return false;
    }
    let _ = sh_eprintln!("{}", format!("\n[{group}] Failed to match snapshots:").red().bold());
    for (key, old, value) in differences {
        let _ = sh_eprintln!("{}", format!("- [{key}] {old} → {value}").red());
    }
    true
}

fn lock_snapshot_dir(dir: &Path, check: bool) -> Result<File> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    let lock = fs::open(dir)?;
    // Windows locks file ranges, so use a stable file in the shared snapshot directory.
    #[cfg(not(unix))]
    let lock = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(".gas-snapshot.lock"))?;
    if check {
        lock.lock()?;
    } else {
        lock.lock_shared()?;
    }
    Ok(lock)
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
            // Publish the first complete baseline without exposing an empty file to other runs.
            let mut builder = tempfile::Builder::new();
            builder.prefix(".gas-snapshot-");
            #[cfg(unix)]
            builder.permissions(Permissions::from_mode(0o666));
            let mut temp = builder.tempfile_in(parent)?;
            temp.write_all(&serde_json::to_vec_pretty(&snapshots)?)?;
            let published = match temp.persist_noclobber(path) {
                Err(err) if err.error.kind() == ErrorKind::Unsupported => {
                    persist_with_lock(err.file, path)?
                }
                Ok(_) => true,
                Err(err) if err.error.kind() == ErrorKind::AlreadyExists => false,
                Err(err) => return Err(err.error.into()),
            };
            if published {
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

/// Serializes first publication on filesystems without no-replace rename or hard links.
fn persist_with_lock(temp: NamedTempFile, path: &Path) -> Result<bool> {
    let lock = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(temp.path().with_file_name(".gas-snapshot-create.lock"))?;
    lock.lock()?;
    if path.try_exists()? {
        return Ok(false);
    }
    temp.persist(path)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_snapshot_wins_without_noreplace() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Core.json");
        for (value, published) in [("first", true), ("second", false)] {
            let mut temp = NamedTempFile::new_in(dir.path()).unwrap();
            temp.write_all(value.as_bytes()).unwrap();
            assert_eq!(persist_with_lock(temp, &path).unwrap(), published);
        }
        assert_eq!(fs::read_to_string(path).unwrap(), "first");
    }
}
