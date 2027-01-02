use crate::{Config, DEPRECATIONS, Warning, soldeer::SoldeerConfig};
use figment::{
    Error, Figment, Metadata, Profile, Provider,
    providers::Serialized,
    value::{Dict, Map, Value},
};
use heck::ToSnakeCase;
use std::collections::{BTreeMap, BTreeSet};

/// Allowed keys for CompilationRestrictions.
const COMPILATION_RESTRICTIONS_KEYS: &[&str] = &[
    "paths",
    "version",
    "compiler",
    "via_ir",
    "bytecode_hash",
    "min_optimizer_runs",
    "optimizer_runs",
    "max_optimizer_runs",
    "min_evm_version",
    "evm_version",
    "max_evm_version",
];

/// Allowed keys for SettingsOverrides.
const SETTINGS_OVERRIDES_KEYS: &[&str] =
    &["name", "via_ir", "evm_version", "optimizer", "optimizer_runs", "bytecode_hash"];

/// Allowed keys for external compiler adapter entries.
const EXTERNAL_COMPILER_KEYS: &[&str] = &["id", "command", "args", "roots", "settings"];

/// Allowed keys for VyperConfig.
/// Required because VyperConfig uses `skip_serializing_if = "Option::is_none"` on all fields,
/// causing the default serialization to produce an empty dict.
const VYPER_KEYS: &[&str] = &[
    "optimize",
    "opt_level",
    "optLevel",
    "path",
    "experimental_codegen",
    "venom_experimental",
    "debug",
    "enable_decimals",
    "venom",
];

/// Allowed keys for DocConfig.
/// Required because DocConfig uses `skip_serializing_if = "Option::is_none"` on some fields
/// (`repository`, `commit`, `path`), whose defaults are `None` and thus excluded from
/// serialization.
const DOC_KEYS: &[&str] =
    &["out", "title", "book", "homepage", "repository", "commit", "path", "ignore"];

/// Allowed keys for StorageCachingConfig.
/// Required because `path` uses `skip_serializing_if = "Option::is_none"` and is excluded from the
/// default serialization.
const RPC_STORAGE_CACHING_KEYS: &[&str] = &["chains", "endpoints", "path"];

/// Allowed keys for SymbolicConfig.
/// Required because some compatibility aliases and empty length collections are skipped by default
/// serialization, but they are still valid user-facing config keys.
pub(crate) const SYMBOLIC_KEYS: &[&str] = &[
    "enabled",
    "seed_corpus",
    "use_fuzz_corpus",
    "corpus_seed_limit",
    "use_fuzz_frontiers",
    "check_invariant_frontiers",
    "live",
    "frontier_limit",
    "frontier_ids",
    "frontier_pcs",
    "frontier_selectors",
    "solver",
    "solver_command",
    "solver_portfolio",
    "solver_portfolio_first_unsat",
    "integer_encoding",
    "timeout",
    "loop",
    "depth",
    "width",
    "max_depth",
    "max_paths",
    "invariant_depth",
    "inductive",
    "inductive_k",
    "exploration_order",
    "max_solver_queries",
    "default_dynamic_length",
    "max_dynamic_length",
    "array_lengths",
    "dynamic_lengths",
    "default_array_lengths",
    "default_bytes_lengths",
    "unbounded_dynamic_lengths",
    "max_calldata_bytes",
    "symbolic_call_targets",
    "dump_smt",
    "storage_layout",
    "unbounded",
    "cse",
];

/// Allowed keys for TracingConfig.
/// Required because empty labels and optional trace depth are skipped by default serialization,
/// but they are still valid user-facing config keys.
const TRACING_KEYS: &[&str] = &[
    "verbosity",
    "labels",
    "disable_labels",
    "compact_labels",
    "trace_depth",
    "decode_internal",
    "external_identification_timeout",
];

/// Allowed keys for the table form of an `[rpc_endpoints]` entry.
const RPC_ENDPOINT_KEYS: &[&str] = &[
    "endpoint",
    "url",
    "endpoints",
    "retries",
    "retry_backoff",
    "compute_units_per_second",
    "auth",
];

/// Allowed keys for an `[etherscan]` entry.
const ETHERSCAN_KEYS: &[&str] = &["key", "url", "chain"];

/// Reserved keys that should not trigger unknown key warnings.
const RESERVED_KEYS: &[&str] = &["extends"];

/// Keys kept for backward compatibility that should not trigger unknown key warnings.
///
/// Network flags are legacy aliases for canonical `network = "..."` values. They remain accepted
/// when the corresponding network support is compiled, but are no longer serialized.
const BACKWARD_COMPATIBLE_KEYS: &[&str] = &[
    "chain",
    "solc_version",
    "tempo",
    "optimism",
    #[cfg(feature = "monad")]
    "monad",
];

const LABELS_KEY: &str = "labels";
const TRACING_LABELS_KEY: &str = "tracing.labels";

/// Generate warnings for unknown sections and deprecated keys
pub struct WarningsProvider<P> {
    provider: P,
    profile: Profile,
    old_warnings: Result<Vec<Warning>, Error>,
}

impl<P: Provider> WarningsProvider<P> {
    const WARNINGS_KEY: &'static str = "__warnings";

    /// Creates a new warnings provider.
    pub fn new(
        provider: P,
        profile: impl Into<Profile>,
        old_warnings: Result<Vec<Warning>, Error>,
    ) -> Self {
        Self { provider, profile: profile.into(), old_warnings }
    }

    /// Creates a new figment warnings provider.
    pub fn for_figment(provider: P, figment: &Figment) -> Self {
        let old_warnings = match figment.extract_inner(Self::WARNINGS_KEY) {
            Err(err) if err.missing() => Ok(Vec::new()),
            warnings => warnings,
        };
        Self::new(provider, figment.profile().clone(), old_warnings)
    }

    /// Collects all warnings.
    pub fn collect_warnings(&self) -> Result<Vec<Warning>, Error> {
        let data = self.provider.data().unwrap_or_default();

        let mut out = self.old_warnings.clone()?;

        // Add warning for unknown sections.
        out.extend(data.keys().filter(|k| !Config::is_standalone_section(k.as_str())).map(
            |unknown_section| {
                let source = self.provider.metadata().source.map(|s| s.to_string());
                Warning::UnknownSection { unknown_section: unknown_section.clone(), source }
            },
        ));

        // Add warning for deprecated keys.
        let deprecated_key_warning = |key| {
            DEPRECATIONS.iter().find_map(|(deprecated_key, new_value)| {
                (key == *deprecated_key).then(|| Warning::DeprecatedKey {
                    old: deprecated_key.to_string(),
                    new: new_value.to_string(),
                })
            })
        };
        let profiles = data
            .iter()
            .filter(|(profile, _)| **profile == Config::PROFILE_SECTION)
            .map(|(_, dict)| dict);

        let deprecated_profile_keys = profiles
            .clone()
            .flat_map(|dict| {
                dict.keys().chain(dict.values().filter_map(Value::as_dict).flat_map(BTreeMap::keys))
            })
            .collect::<BTreeSet<_>>();
        out.extend(deprecated_profile_keys.into_iter().filter_map(deprecated_key_warning));
        self.collect_deprecated_label_warnings(&data, profiles.clone(), &mut out);

        // Check profile keys before standalone sections to preserve warning order.
        if let Ok(default_map) = Serialized::defaults(&Config::default()).data()
            && let Some(default_dict) = default_map.get(&Config::DEFAULT_PROFILE)
        {
            let source = self
                .provider
                .metadata()
                .source
                .map(|s| s.to_string())
                .unwrap_or_else(|| Config::FILE_NAME.to_string());
            let allowed = |key: &str| key == "external_compilers" || default_dict.contains_key(key);
            for (profile, value) in profiles.flatten() {
                let Some(profile_dict) = value.as_dict() else {
                    continue;
                };

                for key in profile_dict.keys() {
                    if !Self::is_deprecated_profile_key(key)
                        && !allowed(key)
                        && !allowed(&key.to_snake_case())
                        && !RESERVED_KEYS.contains(&key.as_str())
                        && key != Self::WARNINGS_KEY
                        && !BACKWARD_COMPATIBLE_KEYS.contains(&key.as_str())
                    {
                        out.push(Warning::UnknownKey {
                            key: key.clone(),
                            profile: profile.clone(),
                            source: source.clone(),
                        });
                    }
                }

                for (section, value) in profile_dict {
                    if let Some(dict) = value.as_dict() {
                        Self::collect_section_warnings(
                            section,
                            dict,
                            default_dict,
                            &source,
                            &mut out,
                        );
                    } else if let Some(items) = value.as_array() {
                        let keys = match section.as_str() {
                            "compilation_restrictions" => COMPILATION_RESTRICTIONS_KEYS,
                            "additional_compiler_profiles" => SETTINGS_OVERRIDES_KEYS,
                            "external_compilers" => EXTERNAL_COMPILER_KEYS,
                            _ => continue,
                        };
                        for item in items.iter().filter_map(Value::as_dict) {
                            Self::warn_unknown_keys(
                                section,
                                item,
                                |key| keys.contains(&key),
                                &source,
                                &mut out,
                            );
                        }
                    }
                }
            }

            for &section in Config::STANDALONE_SECTIONS {
                if let Some(dict) = data.get(&Profile::new(section)) {
                    // `Config::soldeer` is None by default. Only standalone Soldeer tables
                    // have historically been checked against the section's own defaults.
                    if section == "soldeer" {
                        if let Ok(defaults) = Serialized::defaults(SoldeerConfig::default()).data()
                        {
                            Self::warn_unknown_keys(
                                section,
                                dict,
                                |key| defaults.values().any(|d| d.contains_key(key)),
                                &source,
                                &mut out,
                            );
                        }
                    } else {
                        Self::collect_section_warnings(
                            section,
                            dict,
                            default_dict,
                            &source,
                            &mut out,
                        );
                    }
                }
            }
        }

        Ok(out)
    }

    fn collect_section_warnings(
        section: &str,
        dict: &Dict,
        defaults: &Dict,
        source: &str,
        out: &mut Vec<Warning>,
    ) {
        if Self::collect_entry_warnings(section, dict, source, out) {
            return;
        }
        let keys = match section {
            "vyper" => VYPER_KEYS,
            "doc" => DOC_KEYS,
            "symbolic" => SYMBOLIC_KEYS,
            "tracing" => TRACING_KEYS,
            "rpc_storage_caching" => RPC_STORAGE_CACHING_KEYS,
            _ => {
                if let Some(allowed) = defaults.get(section).and_then(Value::as_dict) {
                    Self::warn_unknown_keys(
                        section,
                        dict,
                        |key| allowed.contains_key(key),
                        source,
                        out,
                    );
                }
                return;
            }
        };
        Self::warn_unknown_keys(section, dict, |key| keys.contains(&key), source, out);
    }

    fn warn_unknown_keys(
        section: &str,
        dict: &Dict,
        allowed: impl Fn(&str) -> bool,
        source: &str,
        out: &mut Vec<Warning>,
    ) {
        for key in dict.keys() {
            if !allowed(key) && !allowed(&key.to_snake_case()) {
                out.push(Warning::UnknownSectionKey {
                    key: key.clone(),
                    section: section.to_string(),
                    source: source.to_string(),
                });
            }
        }
    }

    /// Collects warnings for unknown keys in the entries of the sections keyed by alias,
    /// `[rpc_endpoints]` and `[etherscan]`. Returns `false` for other sections.
    fn collect_entry_warnings(
        section_name: &str,
        section_dict: &Dict,
        source: &str,
        out: &mut Vec<Warning>,
    ) -> bool {
        let allowed_keys = match section_name {
            "rpc_endpoints" => RPC_ENDPOINT_KEYS,
            "etherscan" => ETHERSCAN_KEYS,
            _ => return false,
        };
        for (alias, entry) in section_dict {
            // An RPC endpoint can also be a plain URL.
            let Some(entry) = entry.as_dict() else { continue };
            for key in entry.keys() {
                if !allowed_keys.contains(&key.as_str()) {
                    out.push(Warning::UnknownSectionKey {
                        key: key.clone(),
                        section: format!("{section_name}.{alias}"),
                        source: source.to_string(),
                    });
                }
            }
        }
        true
    }

    fn collect_deprecated_label_warnings<'a>(
        &self,
        data: &Map<Profile, Dict>,
        profiles: impl Iterator<Item = &'a Dict>,
        out: &mut Vec<Warning>,
    ) {
        if data.contains_key(&Profile::new(LABELS_KEY)) {
            out.push(Self::deprecated_label_warning("[labels]", "[tracing.labels]"));
        }

        if profiles
            .flat_map(BTreeMap::values)
            .filter_map(Value::as_dict)
            .any(|dict| dict.contains_key(LABELS_KEY))
        {
            out.push(Self::deprecated_label_warning(LABELS_KEY, TRACING_LABELS_KEY));
        }

        if let Some(dict) = data.get(&self.profile)
            && dict.contains_key(LABELS_KEY)
        {
            out.push(Self::deprecated_label_warning(LABELS_KEY, TRACING_LABELS_KEY));
        }
    }

    fn deprecated_label_warning(old: &str, new: &str) -> Warning {
        Warning::DeprecatedKey { old: old.to_string(), new: new.to_string() }
    }

    fn is_deprecated_profile_key(key: &str) -> bool {
        key == LABELS_KEY || DEPRECATIONS.iter().any(|(deprecated_key, _)| *deprecated_key == key)
    }
}

impl<P: Provider> Provider for WarningsProvider<P> {
    fn metadata(&self) -> Metadata {
        if let Some(source) = self.provider.metadata().source {
            Metadata::from("Warnings", source)
        } else {
            Metadata::named("Warnings")
        }
    }

    fn data(&self) -> Result<Map<Profile, Dict>, Error> {
        let warnings = self.collect_warnings()?;
        Ok(Map::from([(
            self.profile.clone(),
            Dict::from([(Self::WARNINGS_KEY.to_string(), Value::serialize(warnings)?)]),
        )]))
    }

    fn profile(&self) -> Option<Profile> {
        Some(self.profile.clone())
    }
}
