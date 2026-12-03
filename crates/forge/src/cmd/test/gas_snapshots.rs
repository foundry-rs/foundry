//! Comparison and persistence of gas snapshot groups produced by Forge tests.

use super::{ProjectPathsAwareFilter, TestArgs, TestOutcome};
use eyre::{Context, Result, bail};
use foundry_common::fs;
use foundry_config::Config;
use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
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
        other_outcomes: &[TestOutcome],
    ) -> Result<()> {
        let mut outcomes = std::iter::once(outcome).chain(other_outcomes);
        let mut passes = Vec::new();
        for outcome in outcomes.clone() {
            let mut groups = BTreeMap::<String, Snapshots>::new();
            for (group, snapshots) in outcome.tests().flat_map(|(_, test)| &test.gas_snapshots) {
                groups
                    .entry(group.clone())
                    .or_default()
                    .extend(snapshots.iter().map(|(key, value)| (key.clone(), value.clone())));
            }
            passes.push(groups);
        }
        if passes.iter().all(BTreeMap::is_empty) {
            return Ok(());
        }
        let check = self.gas_snapshot_check.unwrap_or(config.gas_snapshot_check);
        let emit = self.gas_snapshot_emit.unwrap_or(config.gas_snapshot_emit);
        if check {
            // Check the same baseline that creation will reach through paths like
            // missing/../snapshots.
            if emit && let Some(prefix) = config.snapshots.ancestors().find(|p| p.ends_with("..")) {
                fs::create_dir_all(prefix)?;
            }
            let differences = snapshot_differences(&config.snapshots, passes.iter().flatten())?;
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
                || (self.fail_fast && outcomes.any(|outcome| outcome.failures().next().is_some()));
            let mut passes = passes.into_iter();
            let mut groups = passes.next().unwrap_or_default();
            let mut conflicts = BTreeMap::<_, BTreeSet<_>>::new();
            for (group, snapshots) in passes.flatten() {
                let entries = groups.entry(group.clone()).or_default();
                for (name, value) in snapshots {
                    if let Some(old) = entries.get(&name)
                        && old != &value
                    {
                        let conflict = format_args!(
                            "conflicting gas snapshot [{group}][{name}] across networks: {old} and {value}"
                        );
                        if check {
                            bail!("{conflict}");
                        }
                        if conflicts.entry(group.clone()).or_default().insert(name.clone()) {
                            sh_warn!("{conflict}. Skipping this key.")?;
                        }
                        continue;
                    }
                    entries.insert(name, value);
                }
            }
            for (group, mut snapshots) in groups {
                let skipped = conflicts.remove(&group).unwrap_or_default();
                for key in &skipped {
                    snapshots.remove(key);
                }
                if snapshots.is_empty() && !skipped.is_empty() {
                    continue;
                }
                let path = config.snapshots.join(format!("{group}.json"));
                fs::create_dir_all(path.parent().unwrap_or(&config.snapshots))?;
                write_group(&path, snapshots, filtered, &skipped)
                    .wrap_err_with(|| format!("failed to update snapshot {}", path.display()))?;
            }
        }
        Ok(())
    }
}

fn snapshot_differences<'a>(
    dir: &Path,
    groups: impl Iterator<Item = (&'a String, &'a Snapshots)>,
) -> Result<String> {
    let mut output = String::new();
    let mut baselines = BTreeMap::new();
    for (group, snapshots) in groups {
        let previous = match baselines.entry(group) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let path = dir.join(format!("{group}.json"));
                let baseline = if path.try_exists()? {
                    Some(
                        serde_json::from_slice::<Snapshots>(&fs::locked_read(&path)?)
                            .wrap_err_with(|| {
                                format!("failed to parse snapshot {}", path.display())
                            })?,
                    )
                } else {
                    None
                };
                entry.insert(baseline)
            }
        };
        if let Some(previous) = previous {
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

fn write_group(
    path: &Path,
    mut snapshots: Snapshots,
    filtered: bool,
    skipped: &BTreeSet<String>,
) -> Result<()> {
    let parent = path.parent().expect("snapshot file has a parent");
    let mut options = File::options();
    let read_previous = filtered || !skipped.is_empty();
    options.read(read_previous).write(true);
    let mut file = match options.open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            // Follow a dangling file symlink just as opening its target for creation would.
            if let Ok(target) = path.read_link() {
                return write_group(&parent.join(target), snapshots, filtered, skipped);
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
    if read_previous {
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let previous = serde_json::from_slice::<Snapshots>(&bytes);
        let mut previous = if filtered { previous? } else { previous.unwrap_or_default() };
        if !filtered {
            previous.retain(|key, _| skipped.contains(key));
        }
        previous.extend(snapshots);
        snapshots = previous;
        file.rewind()?;
    }
    let bytes = serde_json::to_vec_pretty(&snapshots)?;
    file.write_all(&bytes)?;
    file.set_len(bytes.len() as u64)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_networks_against_one_gas_snapshot_baseline() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Core.json");
        let group = String::from("Core");
        let eth = Snapshots::from([("eth".into(), "1".into())]);
        let tempo = Snapshots::from([("tempo".into(), "2".into())]);
        fs::write(&path, r#"{"eth":"1","tempo":"0"}"#).unwrap();
        let groups = std::iter::once((&group, &eth)).chain(std::iter::once_with(|| {
            fs::write(&path, r#"{"eth":"0","tempo":"2"}"#).unwrap();
            (&group, &tempo)
        }));
        assert!(!snapshot_differences(dir.path(), groups).unwrap().is_empty());
    }
}
