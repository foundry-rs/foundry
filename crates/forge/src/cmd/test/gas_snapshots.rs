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
        if check {
            let differences = snapshot_differences(&config.snapshots, &groups)?;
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
                // Failed tests may not reach their measurements, so keep existing baselines.
                || outcome.failures().next().is_some();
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
                // Without no-replace rename or hard links, fall back to a plain rename.
                Err(err) if err.error.kind() == ErrorKind::Unsupported => {
                    err.file.persist(path)?;
                    true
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
