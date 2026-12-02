//! Comparison and persistence of gas snapshot groups produced by Forge tests.

use super::{ProjectPathsAwareFilter, TestArgs, TestOutcome};
use eyre::{Context, Result, bail};
use foundry_common::fs;
use foundry_config::Config;
use std::{
    collections::BTreeMap,
    fmt::Write as _,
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
        outcome: &TestOutcome,
    ) -> Result<()> {
        let mut groups = BTreeMap::<String, Snapshots>::new();
        for (_, result) in outcome.tests() {
            for (group, snapshots) in &result.gas_snapshots {
                groups
                    .entry(group.clone())
                    .or_default()
                    .extend(snapshots.iter().map(|(key, value)| (key.clone(), value.clone())));
            }
        }
        if groups.is_empty() {
            return Ok(());
        }
        let check = self.gas_snapshot_check.unwrap_or(config.gas_snapshot_check);
        let emit = self.gas_snapshot_emit.unwrap_or(config.gas_snapshot_emit);
        let dir = &config.snapshots;
        if !emit && (!check || !dir.try_exists()?) {
            return Ok(());
        }

        // Each checker needs a stable view of all groups. Emit-only runs may share the lock.
        let lock = lock_snapshot_dir(dir, check, emit)?;
        if check {
            let differences = snapshot_differences(dir, &groups);
            // A checkout can contain baselines without the Windows writer lock file. If the
            // first writer appeared during the read, discard that view and reread under its lock.
            let differences = if lock.is_none()
                && let Some(_guard) = lock_snapshot_dir(dir, true, false)?
            {
                snapshot_differences(dir, &groups)
            } else {
                differences
            };
            let differences = differences?;
            if !differences.is_empty() {
                sh_eprintln!("{differences}")?;
                bail!("Snapshots differ from previous run");
            }
        }

        if emit {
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
        }
        Ok(())
    }
}

fn snapshot_differences(dir: &Path, groups: &BTreeMap<String, Snapshots>) -> Result<String> {
    let mut output = String::new();
    for (group, snapshots) in groups {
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
    Ok(output)
}

fn lock_snapshot_dir(dir: &Path, check: bool, emit: bool) -> Result<Option<File>> {
    if emit {
        fs::create_dir_all(dir)?;
    }
    #[cfg(unix)]
    let lock = fs::open(dir)?;
    // Windows locks file ranges. A read-only check can use an existing lock file, but should
    // also work on read-only checkouts that have never been updated by Forge.
    #[cfg(not(unix))]
    let lock = match File::options()
        .read(true)
        .write(emit)
        .create(emit)
        .truncate(false)
        .open(dir.join(".gas-snapshot.lock"))
    {
        Err(err) if !emit && err.kind() == ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    if check {
        lock.lock()?;
    } else {
        lock.lock_shared()?;
    }
    Ok(Some(lock))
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
    use crate::{
        cmd::test::FilterArgs,
        result::{SuiteResult, TestResult},
    };
    use std::{
        fs::TryLockError,
        thread,
        time::{Duration, Instant},
    };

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

    #[test]
    fn read_only_check_excludes_emission() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::with_root(dir.path());
        config.snapshots = dir.path().join("snapshots");
        let filter = FilterArgs::default().merge_with_config(&config);
        let args = TestArgs {
            gas_snapshot_check: Some(true),
            gas_snapshot_emit: Some(false),
            ..Default::default()
        };
        let result = TestResult {
            gas_snapshots: BTreeMap::from([(
                "Core".into(),
                Snapshots::from([("value".into(), "2".into())]),
            )]),
            ..Default::default()
        };
        let suite =
            SuiteResult::new(Duration::ZERO, BTreeMap::from([("test".into(), result)]), vec![]);
        let outcome =
            TestOutcome::new(None, BTreeMap::from([("suite".into(), suite)]), false, None);
        args.check_and_write_gas_snapshots(&config, &filter, &outcome).unwrap();
        assert!(!config.snapshots.exists());

        fs::create_dir_all(&config.snapshots).unwrap();
        let path = config.snapshots.join("Core.json");
        fs::write(&path, r#"{"value":"2"}"#).unwrap();
        args.check_and_write_gas_snapshots(&config, &filter, &outcome).unwrap();
        assert_eq!(std::fs::read_dir(&config.snapshots).unwrap().count(), 1);

        thread::scope(|scope| {
            let writer = lock_snapshot_dir(&config.snapshots, false, true).unwrap().unwrap();
            writer.unlock().unwrap();
            // Hold the group file so the checker stays inside its comparison until we release it.
            let group = File::open(&path).unwrap();
            group.lock().unwrap();
            let checker =
                scope.spawn(|| args.check_and_write_gas_snapshots(&config, &filter, &outcome));
            let start = Instant::now();
            let excluded = loop {
                match writer.try_lock_shared() {
                    Err(TryLockError::WouldBlock) => break true,
                    result => result.unwrap(),
                }
                writer.unlock().unwrap();
                if start.elapsed() >= Duration::from_secs(5) {
                    break false;
                }
                thread::sleep(Duration::from_millis(1));
            };
            drop(group);
            checker.join().unwrap().unwrap();
            assert!(excluded, "emit-only writer could acquire the lock during a read-only check");
        });
    }
}
