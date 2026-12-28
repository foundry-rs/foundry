//! Comparison and persistence of gas snapshot groups produced by Forge tests.

use super::{ProjectPathsAwareFilter, TestArgs, TestOutcome};
use eyre::{Context, Result, bail};
use foundry_common::fs;
use foundry_config::Config;
use std::{
    collections::{BTreeMap, BTreeSet},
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
        let check = self.gas_snapshot_check.unwrap_or(config.gas_snapshot_check);
        let emit = self.gas_snapshot_emit.unwrap_or(config.gas_snapshot_emit);
        if !check && !emit {
            return Ok(());
        }

        let mut test_conflicts = BTreeMap::new();
        let outcomes = std::iter::once(outcome).chain(other_outcomes);
        let mut passes = Vec::new();
        for outcome in outcomes.clone() {
            let mut groups = BTreeMap::<String, Snapshots>::new();
            for (group, snapshots) in outcome.tests().flat_map(|(_, test)| &test.gas_snapshots) {
                let entries = groups.entry(group.clone()).or_default();
                for (key, value) in snapshots {
                    if let Some(old) = entries.insert(key.clone(), value.clone())
                        && check
                        && old != *value
                    {
                        test_conflicts.entry((group, key)).or_insert_with(|| {
                            format!(
                                "conflicting gas snapshot [{group}][{key}] across tests: {old} and {value}"
                            )
                        });
                    }
                }
            }
            passes.push(groups);
        }
        if passes.iter().all(BTreeMap::is_empty) {
            return Ok(());
        }
        if check {
            // With missing/../snapshots, lookup misses the baseline until the writer creates
            // missing/. Make the prefix traversable before checking the file we would overwrite.
            if emit && let Some(prefix) = config.snapshots.ancestors().find(|p| p.ends_with("..")) {
                fs::create_dir_all(prefix)?;
            }
            check_gas_snapshots(&config.snapshots, passes.iter().flatten(), &test_conflicts)?;
        }

        if emit {
            let filtered = !filter.is_empty()
                || filter.rerun_failures().is_some()
                || self.build.skip.is_some()
                || filter.has_selection_override
                // Failed or skipped tests may not reach their measurements, so keep existing baselines.
                || outcomes.flat_map(TestOutcome::tests).any(|(_, test)| !test.status.is_success());
            let mut passes = passes.into_iter();
            let mut groups = passes.next().unwrap_or_default();
            let mut conflicts = BTreeMap::<_, BTreeSet<_>>::new();
            for (group, snapshots) in passes.flatten() {
                let entries = groups.entry(group.clone()).or_default();
                for (name, value) in snapshots {
                    if let Some(old) = entries.get(&name)
                        && old != &value
                    {
                        let conflict = snapshot_conflict(&group, &name, old, &value);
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
            // A checked write also needs an unambiguous value for new keys.
            if let Some(conflict) = test_conflicts.into_values().next() {
                bail!("{conflict}");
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

fn check_gas_snapshots<'a>(
    dir: &Path,
    groups: impl Iterator<Item = (&'a String, &'a Snapshots)>,
    test_conflicts: &BTreeMap<(&String, &String), String>,
) -> Result<()> {
    let mut passes_by_group = BTreeMap::<_, Vec<_>>::new();
    for (group, snapshots) in groups {
        passes_by_group.entry(group).or_default().push(snapshots);
    }

    let mut differences = String::new();
    let mut conflicts = Vec::new();
    for (group, passes) in passes_by_group {
        let path = dir.join(format!("{group}.json"));
        if !path.try_exists()? {
            continue;
        }
        let previous: Snapshots = serde_json::from_slice(&fs::locked_read(&path)?)
            .wrap_err_with(|| format!("failed to parse snapshot {}", path.display()))?;
        let mut show_title = true;
        for (key, old) in previous {
            let mut values = passes.iter().filter_map(|pass| pass.get(&key));
            let Some(first) = values.next() else { continue };
            if let Some(other) = values.find(|value| *value != first) {
                conflicts.push(snapshot_conflict(group, &key, first, other));
            } else if let Some(conflict) = test_conflicts.get(&(group, &key)) {
                conflicts.push(conflict.clone());
            } else if first != &old {
                if show_title {
                    let title = format_args!("\n[{group}] Failed to match snapshots:");
                    writeln!(differences, "{}", title.red().bold())?;
                    show_title = false;
                }
                writeln!(differences, "{}", format_args!("- [{key}] {old} → {first}").red())?;
            }
        }
    }
    if !differences.is_empty() {
        sh_eprintln!("{differences}")?;
    }
    if !conflicts.is_empty() {
        bail!("{}", conflicts.join("\n"));
    }
    if !differences.is_empty() {
        bail!("Snapshots differ from previous run");
    }
    Ok(())
}

fn snapshot_conflict(group: &str, key: &str, first: &str, other: &str) -> String {
    format!("conflicting gas snapshot [{group}][{key}] across networks: {first} and {other}")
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
        assert!(check_gas_snapshots(dir.path(), groups, &BTreeMap::new()).is_err());
    }
}
