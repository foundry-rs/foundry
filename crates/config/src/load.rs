//! Profile selection, provider composition and config extraction.

use crate::{
    Config, DenyLevel, FsPermissions, FuzzDictionaryConfig, InvariantWorkers,
    STANDALONE_FALLBACK_SECTIONS, SolcReq, Warning,
    error::ExtractConfigError,
    etherscan::{EtherscanEnvProvider, FoundryEtherscanEnvProvider},
    filter::GlobMatcher,
    find_project_root,
    fs_permissions::PathPermission,
    providers::*,
};
use figment::{
    Error, Figment, Metadata, Profile, Provider,
    providers::{Env, Format, Serialized, Toml},
    value::{Dict, Map, Value},
};
use foundry_compilers::{
    ProjectPathsConfig, artifacts::remappings::Remapping, utils::canonicalized,
};
use std::{
    borrow::Cow,
    path::{Path, PathBuf},
    str::FromStr,
};

#[cfg(not(test))]
static SELECTED_PROFILE: std::sync::OnceLock<Profile> = std::sync::OnceLock::new();

impl Config {
    /// Loads the `Config` from the current directory.
    ///
    /// See [`figment`](Self::figment) for more details.
    pub fn load() -> Result<Self, ExtractConfigError> {
        Self::from_provider(Self::figment())
    }

    /// Loads the `Config` with the given `providers` preset.
    ///
    /// See [`figment`](Self::figment) for more details.
    pub fn load_with_providers(providers: FigmentProviders) -> Result<Self, ExtractConfigError> {
        Self::from_provider(Self::default().to_figment(providers))
    }

    /// Loads the `Config` from the given root directory.
    ///
    /// See [`figment_with_root`](Self::figment_with_root) for more details.
    #[track_caller]
    pub fn load_with_root(root: impl AsRef<Path>) -> Result<Self, ExtractConfigError> {
        Self::from_provider(Self::figment_with_root(root.as_ref()))
    }

    /// Loads the configuration of the dependency at the given root directory, allowing profile
    /// fallback.
    ///
    /// Environment variables other than `FOUNDRY_PROFILE`, including `FOUNDRY_CONFIG`, do not
    /// apply; see [`FigmentProviders::Dependency`]. Unlike
    /// [`load_with_root`](Self::load_with_root), if the selected profile (via
    /// `FOUNDRY_PROFILE`) does not exist in the config, this falls back to the default profile
    /// instead of returning an error, since dependencies may not define all profiles the main
    /// project uses.
    #[track_caller]
    pub fn load_dependency_with_root(root: impl AsRef<Path>) -> Result<Self, ExtractConfigError> {
        let figment = Self::with_root(root.as_ref()).to_figment(FigmentProviders::Dependency);
        Self::from_figment(figment, false)
    }

    /// Attempts to extract a `Config` from `provider`, returning the result.
    ///
    /// # Example
    ///
    /// ```rust
    /// use figment::providers::{Env, Format, Toml};
    /// use foundry_config::Config;
    ///
    /// // Use foundry's default `Figment`, but allow values from `other.toml`
    /// // to supersede its values.
    /// let figment = Config::figment().merge(Toml::file("other.toml").nested());
    ///
    /// let config = Config::from_provider(figment);
    /// ```
    #[doc(alias = "try_from")]
    pub fn from_provider<T: Provider>(provider: T) -> Result<Self, ExtractConfigError> {
        trace!(target: "foundry_config", "load config with provider: {:?}", provider.metadata());
        Self::from_figment(Figment::from(provider.legacy_labels()), true)
    }

    /// Applies an inline provider on top of the current config without reloading external
    /// providers such as `foundry.toml`, env vars, or remappings.
    pub fn merge_inline_provider<T: Provider>(&self, provider: T) -> Result<Self, Error> {
        self.merge_inline_figment(Figment::from(provider.legacy_labels()))
    }

    fn merge_inline_figment(&self, provider: Figment) -> Result<Self, Error> {
        let provider = provider.select(self.profile.clone());
        let invariant_corpus_random_sequence_weight_configured =
            self.invariant.corpus_random_sequence_weight_configured
                || provider.contains("invariant.corpus_random_sequence_weight")
                || provider
                    .extract_inner::<bool>("invariant.corpus_random_sequence_weight_configured")
                    .unwrap_or(false);
        let invariant_workers_configured = self.invariant.workers_configured
            || provider.contains("invariant.workers")
            || provider.extract_inner::<bool>("invariant.workers_configured").unwrap_or(false)
            || provider.extract_inner::<InvariantWorkers>("invariant.workers").is_ok();
        let figment = self.to_figment(FigmentProviders::None).merge(provider);
        let mut config = figment.extract::<Self>()?;
        config.profile = self.profile.clone();
        config.profiles = self.profiles.clone();
        // The project root anchors `fs_permissions` and the `foundry.toml` write guard, so inline
        // config must not be able to move it.
        config.root = self.root.clone();
        config.invariant.corpus_random_sequence_weight_configured =
            invariant_corpus_random_sequence_weight_configured;
        config.invariant.workers_configured = invariant_workers_configured;
        config.restrict_inline_config = self.restrict_inline_config;
        config.normalize_hardfork_settings()?;
        if self.restrict_inline_config
            && let Some(change) = self.restricted_inline_change(&config)
        {
            return Err(Error::from(format!("inline config cannot {change} in generated tests")));
        }

        Ok(config)
    }

    /// Returns what a restricted inline config changed that it must not: a raised bound on the work
    /// of a test, or any setting outside a few that only steer the fuzzer and invariant runs. An
    /// allowlist, so a new setting, such as a path that Forge writes to, stays fixed.
    fn restricted_inline_change(&self, inline: &Self) -> Option<String> {
        let (fuzz, invariant) = (&inline.fuzz, &inline.invariant);
        // The fuzzer takes no limit on rejects for zero.
        let rejects = |rejects: u32| if rejects == 0 { u32::MAX } else { rejects };
        let caps_raised = |base: &FuzzDictionaryConfig, inline: &FuzzDictionaryConfig| {
            inline.max_fuzz_dictionary_addresses > base.max_fuzz_dictionary_addresses
                || inline.max_fuzz_dictionary_values > base.max_fuzz_dictionary_values
                || inline.max_fuzz_dictionary_literals > base.max_fuzz_dictionary_literals
        };
        let raised = [
            ("fuzz.runs", fuzz.runs > self.fuzz.runs),
            (
                "fuzz.max_test_rejects",
                rejects(fuzz.max_test_rejects) > rejects(self.fuzz.max_test_rejects),
            ),
            ("fuzz.dictionary", caps_raised(&self.fuzz.dictionary, &fuzz.dictionary)),
            (
                "invariant.dictionary",
                caps_raised(&self.invariant.dictionary, &invariant.dictionary),
            ),
            ("invariant.runs", invariant.runs > self.invariant.runs),
            ("invariant.depth", invariant.depth > self.invariant.depth),
            ("invariant.min_depth", invariant.min_depth > self.invariant.min_depth),
            (
                "invariant.shrink_run_limit",
                invariant.shrink_run_limit > self.invariant.shrink_run_limit,
            ),
            (
                "invariant.max_assume_rejects",
                invariant.max_assume_rejects > self.invariant.max_assume_rejects,
            ),
        ];
        if let Some((key, _)) = raised.into_iter().find(|(_, raised)| *raised) {
            return Some(format!("raise `{key}`"));
        }
        let mut allowed = inline.clone();
        allowed.fuzz.runs = self.fuzz.runs;
        allowed.fuzz.max_test_rejects = self.fuzz.max_test_rejects;
        allowed.fuzz.dictionary = self.fuzz.dictionary;
        allowed.fuzz.show_logs = self.fuzz.show_logs;
        allowed.invariant.runs = self.invariant.runs;
        allowed.invariant.depth = self.invariant.depth;
        allowed.invariant.min_depth = self.invariant.min_depth;
        allowed.invariant.depth_mode = self.invariant.depth_mode;
        allowed.invariant.shrink_run_limit = self.invariant.shrink_run_limit;
        allowed.invariant.max_assume_rejects = self.invariant.max_assume_rejects;
        allowed.invariant.call_override = self.invariant.call_override;
        allowed.invariant.dictionary = self.invariant.dictionary;
        allowed.invariant.max_time_delay = self.invariant.max_time_delay;
        allowed.invariant.max_block_delay = self.invariant.max_block_delay;
        allowed.invariant.check_interval = self.invariant.check_interval;
        allowed.invariant.call_gas_limit = self.invariant.call_gas_limit;
        allowed.invariant.max_gas_price = self.invariant.max_gas_price;
        allowed.invariant.gas_starvation_weight = self.invariant.gas_starvation_weight;
        allowed.invariant.show_metrics = self.invariant.show_metrics;
        allowed.invariant.show_solidity = self.invariant.show_solidity;
        allowed.allow_internal_expect_revert = self.allow_internal_expect_revert;
        fn changed_key(base: &serde_json::Value, other: &serde_json::Value) -> Option<String> {
            match (base, other) {
                (serde_json::Value::Object(base), serde_json::Value::Object(other)) => {
                    base.keys().chain(other.keys()).find_map(|key| {
                        let null = serde_json::Value::Null;
                        let (a, b) =
                            (base.get(key).unwrap_or(&null), other.get(key).unwrap_or(&null));
                        changed_key(a, b).map(|rest| {
                            if rest.is_empty() { key.clone() } else { format!("{key}.{rest}") }
                        })
                    })
                }
                _ => (base != other).then(String::new),
            }
        }
        let (Ok(base), Ok(allowed)) = (serde_json::to_value(self), serde_json::to_value(&allowed))
        else {
            return Some("change settings that do not serialize".to_string());
        };
        Some(format!("change `{}`", changed_key(&base, &allowed)?))
    }

    #[doc(hidden)]
    #[deprecated(note = "use `Config::from_provider` instead")]
    pub fn try_from<T: Provider>(provider: T) -> Result<Self, ExtractConfigError> {
        Self::from_provider(provider)
    }

    fn from_figment(figment: Figment, strict_profile: bool) -> Result<Self, ExtractConfigError> {
        let mut config = figment.extract::<Self>().map_err(ExtractConfigError::new)?;
        config.invariant.corpus_random_sequence_weight_configured =
            figment_value_is_configured(&figment, "invariant.corpus_random_sequence_weight");
        config.invariant.workers_configured =
            figment_value_is_configured(&figment, "invariant.workers");
        let selected_profile = figment.profile().clone();

        // The `"profile"` profile contains all the profiles as keys.
        fn add_profile(profiles: &mut Vec<Profile>, profile: &Profile) {
            if !profiles.contains(profile) {
                profiles.push(profile.clone());
            }
        }
        let figment = figment.select(Self::PROFILE_SECTION);
        if let Ok(data) = figment.data()
            && let Some(profiles) = data.get(&Profile::new(Self::PROFILE_SECTION))
        {
            for profile in profiles.keys() {
                add_profile(&mut config.profiles, &Profile::new(profile));
            }
        }
        add_profile(&mut config.profiles, &Self::DEFAULT_PROFILE);

        // Check if the selected profile exists.
        if config.profiles.contains(&selected_profile) {
            config.profile = selected_profile;
        } else {
            // Fall back to the default profile. In strict mode (top-level loads), emit a warning
            // so users are informed when an unknown profile (e.g. via `FOUNDRY_PROFILE`) is
            // selected; the silent fallback is reserved for nested lib configs.
            if strict_profile {
                config
                    .warnings
                    .push(Warning::UnknownProfile { profile: selected_profile.to_string() });
            }
            config.profile = Self::DEFAULT_PROFILE;
        }

        config.normalize_optimizer_settings();
        config.normalize_hardfork_settings().map_err(ExtractConfigError::new)?;

        // Validate optimizer_runs does not exceed u32::MAX (Solidity compiler limit)
        if let Some(runs) = config.optimizer_runs
            && runs > u32::MAX as usize
        {
            return Err(ExtractConfigError::new(Error::from(format!(
                "`optimizer_runs` value {} exceeds maximum allowed value of {}",
                runs,
                u32::MAX
            ))));
        }

        Ok(config)
    }

    fn normalize_hardfork_settings(&mut self) -> Result<(), Error> {
        self.networks.validate()?;
        let Some(hardfork) = self.hardfork else { return Ok(()) };
        self.networks = self.networks.normalize_for_hardfork(hardfork)?;
        Ok(())
    }

    fn uses_default_src(&self) -> bool {
        self.src == Path::new(Self::DEFAULT_SRC)
    }

    /// Returns the populated [Figment] using the requested [FigmentProviders] preset.
    ///
    /// This will merge various providers, such as env,toml,remappings into the figment if
    /// requested.
    pub fn to_figment(&self, providers: FigmentProviders) -> Figment {
        // Note that `Figment::from` here is a method on `Figment` rather than the `From` impl below

        if providers.is_none() {
            return Figment::from(self);
        }

        let root = self.root.as_path();
        let profile = Self::selected_profile();
        let figment = Figment::default()
            .merge(DappHardhatDirProvider { root, detect_src: self.uses_default_src() });
        let mut figment = self.merge_toml_files(figment, &profile, !providers.is_dependency());

        // merge environment variables
        if !providers.is_dependency() {
            figment = Self::merge_prefixed_env(
                figment.merge(DappEnvCompatProvider).merge(EtherscanEnvProvider::default()),
                &profile,
            );
        }

        // only resolve remappings if all providers are requested
        if providers.is_all() {
            // we try to merge remappings after we've merged all other providers, this prevents
            // redundant fs lookups to determine the default remappings that are eventually updated
            // by other providers, like the toml file
            let remappings = RemappingsProvider {
                auto_detect_remappings: figment
                    .extract_inner::<bool>("auto_detect_remappings")
                    .unwrap_or(true),
                lib_paths: figment
                    .extract_inner::<Vec<PathBuf>>("libs")
                    .map(Cow::Owned)
                    .unwrap_or_else(|_| Cow::Borrowed(&self.libs)),
                root,
                remappings: figment.extract_inner::<Vec<Remapping>>("remappings"),
                project_paths: [("src", &self.src), ("test", &self.test), ("script", &self.script)]
                    .into_iter()
                    .map(|(key, default)| {
                        figment.extract_inner::<PathBuf>(key).unwrap_or_else(|_| default.clone())
                    })
                    .collect(),
                include_paths: figment
                    .extract_inner::<Vec<PathBuf>>("include_paths")
                    .unwrap_or_else(|_| self.include_paths.clone()),
                warnings: match figment.extract_inner::<Vec<Warning>>("__warnings") {
                    Err(error) if error.missing() => Ok(Vec::new()),
                    warnings => warnings,
                },
            };
            figment = figment.merge(remappings);
        }

        let weight_configured = self.invariant.corpus_random_sequence_weight_configured
            || figment_value_is_configured(&figment, "invariant.corpus_random_sequence_weight");
        let invariant_workers_configured = self.invariant.workers_configured
            || figment.extract_inner::<bool>("invariant.workers_configured").unwrap_or_else(|_| {
                figment.extract_inner::<InvariantWorkers>("invariant.workers").is_ok()
            });

        // normalize defaults
        figment = self.normalize_defaults(figment);
        if weight_configured {
            figment = figment.merge(("invariant.corpus_random_sequence_weight_configured", true));
        }
        if invariant_workers_configured {
            figment = figment.merge(("invariant.workers_configured", true));
        }

        Figment::from(self).merge(figment).select(profile)
    }

    /// Merges the `DAPP_` and `FOUNDRY_` environment variables into `figment` and selects
    /// `profile`.
    ///
    /// They go into `profile` rather than figment's global profile, which would outrank the
    /// command-line options merged later.
    fn merge_prefixed_env(figment: Figment, profile: &Profile) -> Figment {
        figment
            .merge(
                Env::prefixed("DAPP_")
                    .ignore(Self::DAPP_ENV_IGNORED)
                    .ignore_empty(true)
                    .profile(profile.clone())
                    .legacy_labels(),
            )
            .merge(
                Env::prefixed("DAPP_TEST_")
                    .ignore(Self::DAPP_TEST_ENV_IGNORED)
                    .ignore_empty(true)
                    .profile(profile.clone())
                    .legacy_labels(),
            )
            .merge(
                Env::prefixed("FOUNDRY_")
                    .ignore(Self::FOUNDRY_ENV_IGNORED)
                    .ignore_empty(true)
                    // `FOUNDRY_CHAIN` is an alias, so `FOUNDRY_CHAIN_ID` takes precedence.
                    .filter(|key| {
                        // `FoundryEtherscanEnvProvider` routes this one by its value.
                        key != "ETHERSCAN_API_KEY"
                            && (key != "CHAIN"
                                || Env::var("FOUNDRY_CHAIN_ID")
                                    .is_none_or(|value| value.is_empty()))
                    })
                    .map(|key| Self::foundry_env_key(key.as_str()).into())
                    .profile(profile.clone())
                    .legacy_labels(),
            )
            .merge(FoundryEtherscanEnvProvider)
            .select(profile.clone())
    }

    /// Returns whether the `value` of a command-line option outranks the `FOUNDRY_` environment
    /// variable for the config `key` it sets.
    ///
    /// Options do, but clap doesn't tell them apart from `fallback`, the environment variable that
    /// the option itself reads and that ranks below `FOUNDRY_` variables. A `value` equal to
    /// `fallback` is therefore taken to come from it.
    pub fn option_outranks_env<T: FromStr + PartialEq>(
        key: &str,
        value: &T,
        fallback: &str,
    ) -> bool {
        let is_fallback = std::env::var(fallback)
            .is_ok_and(|fallback| fallback.parse::<T>().is_ok_and(|fallback| fallback == *value));
        !is_fallback
            || !Self::merge_prefixed_env(Figment::new(), &Self::selected_profile()).contains(key)
    }

    /// Returns the default figment
    ///
    /// The default figment reads from the following sources, in ascending
    /// priority order:
    ///
    ///   1. [`Config::default()`] (see [defaults](#defaults))
    ///   2. `foundry.toml` _or_ filename in `FOUNDRY_CONFIG` environment variable
    ///   3. `FOUNDRY_` prefixed environment variables
    ///
    /// The profile selected is the value set in the `FOUNDRY_PROFILE`
    /// environment variable. If it is not set, it defaults to `default`.
    ///
    /// # Example
    ///
    /// ```rust
    /// use foundry_config::Config;
    /// use serde::Deserialize;
    ///
    /// let my_config = Config::figment().extract::<Config>();
    /// ```
    pub fn figment() -> Figment {
        Self::default().into()
    }

    /// Returns the default figment enhanced with additional context extracted from the provided
    /// root, like remappings and directories.
    ///
    /// # Example
    ///
    /// ```rust
    /// use foundry_config::Config;
    /// use serde::Deserialize;
    ///
    /// let my_config = Config::figment_with_root(".").extract::<Config>();
    /// ```
    pub fn figment_with_root(root: impl AsRef<Path>) -> Figment {
        Self::with_root(root.as_ref()).into()
    }

    /// Returns the figment of the project that contains the current directory, with `providers`.
    ///
    /// If the project root cannot be determined, for example because the current directory cannot
    /// be read, extracting from the returned figment fails with that error.
    pub fn current_project_figment(providers: FigmentProviders) -> Figment {
        match find_project_root(None) {
            Ok(root) => Self::with_root(&root).to_figment(providers),
            Err(err) => Figment::from(ProjectRootErrorProvider(err)),
        }
    }

    #[doc(hidden)]
    #[track_caller]
    pub fn figment_with_root_opt(root: Option<&Path>) -> Figment {
        let root = match root {
            Some(root) => root,
            None => &find_project_root(None).expect("could not determine project root"),
        };
        Self::figment_with_root(root)
    }

    /// Creates a new Config that adds additional context extracted from the provided root.
    ///
    /// # Example
    ///
    /// ```rust
    /// use foundry_config::Config;
    /// let my_config = Config::with_root(".");
    /// ```
    pub fn with_root(root: impl AsRef<Path>) -> Self {
        Self::_with_root(root.as_ref())
    }

    fn _with_root(root: &Path) -> Self {
        // Autodetect the source, artifact and library directories from `root`.
        let paths = ProjectPathsConfig::builder()
            // The builder autodetects remappings too, which is a separate and far more expensive
            // scan: it recursively walks every directory under every library path. Only the
            // directories are read below, so opt out of it.
            .remappings(Vec::new())
            .build_with_root::<()>(root);
        let artifacts: PathBuf = paths.artifacts.file_name().unwrap().into();
        let mut config = Self::default();
        if config.uses_default_src() {
            config.src = paths.sources.file_name().unwrap().into();
        }
        config.root = paths.root;
        config.out = artifacts.clone();
        config.libs =
            paths.libraries.into_iter().map(|lib| lib.file_name().unwrap().into()).collect();
        config.fs_permissions = FsPermissions::new([PathPermission::read(artifacts)]);
        config
    }

    /// Returns the selected profile.
    ///
    /// If the `FOUNDRY_PROFILE` env variable is not set, this returns the `DEFAULT_PROFILE`.
    pub fn selected_profile() -> Profile {
        // Can't cache in tests because the env var can change.
        #[cfg(test)]
        {
            Self::force_selected_profile()
        }
        #[cfg(not(test))]
        {
            SELECTED_PROFILE.get_or_init(Self::force_selected_profile).clone()
        }
    }

    /// Sets the selected profile before it is initialized.
    ///
    /// Returns the previously selected profile if it was already initialized to a different value.
    pub fn try_set_selected_profile(profile: Profile) -> Result<(), Profile> {
        #[cfg(test)]
        {
            let _ = profile;
            Ok(())
        }
        #[cfg(not(test))]
        {
            match SELECTED_PROFILE.set(profile) {
                Ok(()) => Ok(()),
                Err(profile) if SELECTED_PROFILE.get() == Some(&profile) => Ok(()),
                Err(_) => Err(SELECTED_PROFILE.get().expect("profile initialized").clone()),
            }
        }
    }

    fn force_selected_profile() -> Profile {
        Profile::from_env_or("FOUNDRY_PROFILE", Self::DEFAULT_PROFILE)
    }

    /// Returns whether config overrides can exclude tests from the default suite.
    pub fn has_test_selection_override(&self) -> bool {
        if !self.skip.is_empty()
            && ["FOUNDRY_SKIP", "DAPP_TEST_SKIP", "DAPP_SKIP"]
                .iter()
                .any(|key| Env::var(key).is_some_and(|value| !value.is_empty()))
        {
            return true;
        }
        if self.profile == Self::DEFAULT_PROFILE
            && ["FOUNDRY_TEST", "DAPP_TEST_TEST", "DAPP_TEST"]
                .iter()
                .all(|key| Env::var(key).is_none())
        {
            return false;
        }

        let defaults = self.merge_toml_files(Figment::new(), &Self::DEFAULT_PROFILE, true);
        if self.profile != Self::DEFAULT_PROFILE && !self.skip.is_empty() {
            let default_skip =
                defaults.extract_inner::<Vec<GlobMatcher>>("skip").unwrap_or_default();
            if self.skip.iter().any(|pattern| !default_skip.contains(pattern)) {
                return true;
            }
        }
        let default_test =
            defaults.extract_inner::<PathBuf>("test").unwrap_or_else(|_| Self::DEFAULT_TEST.into());
        let default_test = canonicalized(self.root.join(default_test));
        let test = canonicalized(self.root.join(&self.test));
        !default_test.starts_with(test)
    }

    fn merge_toml_files(&self, mut figment: Figment, profile: &Profile, use_env: bool) -> Figment {
        let merge = |figment, env, path| {
            let provider = TomlFileProvider::new(env, path, profile.clone());
            Self::merge_toml_provider(figment, provider, profile.clone(), use_env)
        };
        if let Some(global_toml) = Self::foundry_dir_toml().filter(|p| p.exists()) {
            figment = merge(figment, None, global_toml);
        }
        merge(figment, use_env.then_some("FOUNDRY_CONFIG"), self.get_config_path())
    }

    /// Merges `toml_provider` for `profile` into `figment`.
    ///
    /// If `solc_env` is set, `FOUNDRY_SOLC_VERSION` and `DAPP_SOLC_VERSION` override its `solc`.
    fn merge_toml_provider(
        mut figment: Figment,
        toml_provider: impl Provider,
        profile: Profile,
        solc_env: bool,
    ) -> Figment {
        figment = figment.select(profile.clone());

        // add warnings
        figment = {
            let warnings = WarningsProvider::for_figment(&toml_provider, &figment);
            figment.merge(warnings)
        };

        // use [profile.<profile>] as [<profile>]
        let mut profiles = vec![Self::DEFAULT_PROFILE];
        if profile != Self::DEFAULT_PROFILE {
            profiles.push(profile.clone());
        }
        // Apply key fixes before selecting profiles, while standalone sections and profile names
        // are still distinguishable.
        let provider =
            BackwardsCompatTomlProvider { provider: ForcedSnakeCaseData(toml_provider), solc_env };
        let provider = &provider.strict_select(profiles);
        // Config files must not move the project root. Only profile merges drop `root`, since
        // standalone sections may use it as a key, e.g. an `[rpc_endpoints]` alias.
        let profile_provider = &IgnoreRootProvider(provider);

        // merge the default profile as a base
        if profile != Self::DEFAULT_PROFILE {
            figment =
                figment.merge(profile_provider.rename(Self::DEFAULT_PROFILE, profile.clone()));
        }
        // merge special keys into config
        for standalone_key in Self::STANDALONE_SECTIONS {
            if let Some((_, fallback)) =
                STANDALONE_FALLBACK_SECTIONS.iter().find(|(key, _)| standalone_key == key)
            {
                figment = figment.merge(
                    provider
                        .fallback(standalone_key, fallback)
                        .wrap(profile.clone(), standalone_key),
                );
            } else {
                figment = figment.merge(provider.wrap(profile.clone(), standalone_key));
            }
        }
        // merge the profile
        figment = figment.merge(profile_provider);
        figment
    }

    /// Check if any defaults need to be normalized.
    ///
    /// This normalizes the default `evm_version` if a `solc` was provided in the config.
    ///
    /// See also <https://github.com/foundry-rs/foundry/issues/7014>
    fn normalize_defaults(&self, mut figment: Figment) -> Figment {
        if figment.contains("evm_version") {
            return figment;
        }

        // Normalize `evm_version` based on the provided solc version. Local compiler paths are
        // never executed while loading config.
        if let Ok(SolcReq::Version(version)) = figment.extract_inner::<SolcReq>("solc")
            && let Some(version) = self.evm_version.normalize_version_solc(&version)
        {
            let profile = figment.profile().clone();
            figment = figment.merge(Serialized::default("evm_version", version).profile(profile));
        }

        // Normalize `deny` based on the provided `deny_warnings` value.
        if figment.extract_inner::<bool>("deny_warnings").unwrap_or(false)
            && figment.extract_inner("deny") == Ok(DenyLevel::Never)
        {
            figment = figment.merge(("deny", DenyLevel::Warnings));
        }

        figment
    }
}

impl From<Config> for Figment {
    fn from(c: Config) -> Self {
        (&c).into()
    }
}
impl From<&Config> for Figment {
    fn from(c: &Config) -> Self {
        c.to_figment(FigmentProviders::All)
    }
}

/// Determines what providers should be used when loading the [`Figment`] for a [`Config`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FigmentProviders {
    /// Include all providers.
    #[default]
    All,
    /// Only include necessary providers that are useful for cast commands.
    ///
    /// This will exclude more expensive providers such as remappings.
    Cast,
    /// Only include necessary providers that are useful for anvil.
    ///
    /// This will exclude more expensive providers such as remappings.
    Anvil,
    /// Only include the providers that describe a dependency's own configuration.
    ///
    /// This reads the `foundry.toml` in the dependency's root and the global `foundry.toml`. It
    /// excludes remappings and environment variables other than `FOUNDRY_PROFILE`, including
    /// `FOUNDRY_CONFIG`, since those configure the top-level project.
    Dependency,
    /// Don't include any providers.
    None,
}

impl FigmentProviders {
    /// Returns true if all providers should be included.
    pub const fn is_all(&self) -> bool {
        matches!(self, Self::All)
    }

    /// Returns true if this is the cast preset.
    pub const fn is_cast(&self) -> bool {
        matches!(self, Self::Cast)
    }

    /// Returns true if this is the anvil preset.
    pub const fn is_anvil(&self) -> bool {
        matches!(self, Self::Anvil)
    }

    /// Returns true if this is the dependency preset.
    pub const fn is_dependency(&self) -> bool {
        matches!(self, Self::Dependency)
    }

    /// Returns true if no providers should be included.
    pub const fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }
}

fn figment_value_is_configured(figment: &Figment, key: &str) -> bool {
    figment.extract_inner::<bool>(&format!("{key}_configured")).unwrap_or_else(|_| {
        figment
            .find_metadata(key)
            .is_some_and(|metadata| metadata.name.as_ref() != "Foundry Config")
    })
}

/// Parses a config profile
///
/// All `Profile` date is ignored by serde, however the `Config::to_string_pretty` includes it and
/// returns a toml table like
///
/// ```toml
/// #[profile.default]
/// src = "..."
/// ```
/// This ignores the `#[profile.default]` part in the toml
pub fn parse_with_profile<T: serde::de::DeserializeOwned>(
    s: &str,
) -> Result<Option<(Profile, T)>, Error> {
    let figment = Config::merge_toml_provider(
        Figment::new(),
        Toml::string(s).nested(),
        Config::DEFAULT_PROFILE,
        true,
    );
    if figment.profiles().any(|p| p == Config::DEFAULT_PROFILE) {
        Ok(Some((Config::DEFAULT_PROFILE, figment.select(Config::DEFAULT_PROFILE).extract()?)))
    } else {
        Ok(None)
    }
}

impl Provider for Config {
    fn metadata(&self) -> Metadata {
        Metadata::named("Foundry Config")
    }

    #[track_caller]
    fn data(&self) -> Result<Map<Profile, Dict>, figment::Error> {
        let mut data = Serialized::defaults(self).data()?;
        let root = Value::serialize(&self.root)?;
        let labels = Value::serialize(&self.labels)?;
        if let Some(entry) = data.get_mut(&Self::DEFAULT_PROFILE) {
            entry.insert("root".to_string(), root.clone());
            entry.insert("labels".to_string(), labels.clone());
            normalize_legacy_labels_in_profile(entry);
        }
        if let Some(entry) = data.get_mut(&self.profile) {
            entry.insert("root".to_string(), root);
            entry.insert("labels".to_string(), labels);
            normalize_legacy_labels_in_profile(entry);
        }
        Ok(data)
    }

    fn profile(&self) -> Option<Profile> {
        Some(self.profile.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::{Address, map::AddressHashMap};
    use similar_asserts::assert_eq;

    #[test]
    fn test_label_aliases_preserve_provider_precedence() {
        let address = Address::with_last_byte(1);
        let labels = |label: &str| AddressHashMap::from_iter([(address, label.to_string())]);
        let provider = |global: &str, local: &str| {
            let figment = Config::merge_toml_provider(
                Figment::from(Config::default()),
                Toml::string(global).nested(),
                Config::DEFAULT_PROFILE,
                true,
            );
            Config::merge_toml_provider(
                figment,
                Toml::string(local).nested(),
                Config::DEFAULT_PROFILE,
                true,
            )
        };

        let config = Config::from_provider(provider(
            r#"[tracing.labels]
            0x0000000000000000000000000000000000000001 = "global""#,
            r#"[labels]
            0x0000000000000000000000000000000000000001 = "local""#,
        ))
        .unwrap();
        assert_eq!(config.tracing.labels, labels("local"));

        let config = Config::from_provider(provider(
            r#"[labels]
            0x0000000000000000000000000000000000000001 = "global""#,
            r#"[tracing.labels]
            0x0000000000000000000000000000000000000001 = "local""#,
        ))
        .unwrap();
        assert_eq!(config.tracing.labels, labels("local"));
    }

    #[test]
    fn restricted_inline_config_only_lowers_limits() {
        let base = Config::default();
        let change = |edit: fn(&mut Config)| {
            let mut inline = base.clone();
            edit(&mut inline);
            base.restricted_inline_change(&inline)
        };
        assert_eq!(change(|c| c.fuzz.max_test_rejects = 1), None);
        // Zero takes no limit on rejects.
        assert_eq!(
            change(|c| c.fuzz.max_test_rejects = 0),
            Some("raise `fuzz.max_test_rejects`".into())
        );
        assert_eq!(change(|c| c.fuzz.dictionary.dictionary_weight = 0), None);
        assert_eq!(change(|c| c.fuzz.dictionary.max_fuzz_dictionary_values = 1), None);
        assert_eq!(
            change(|c| c.fuzz.dictionary.max_fuzz_dictionary_values = usize::MAX),
            Some("raise `fuzz.dictionary`".into())
        );
        assert_eq!(
            change(|c| c.invariant.dictionary.max_fuzz_dictionary_literals = usize::MAX),
            Some("raise `invariant.dictionary`".into())
        );
        assert_eq!(
            change(|c| c.fuzz.fail_on_revert = !c.fuzz.fail_on_revert),
            Some("change `fuzz.fail_on_revert`".into())
        );
        assert_eq!(
            change(|c| c.invariant.fail_on_revert = !c.invariant.fail_on_revert),
            Some("change `invariant.fail_on_revert`".into())
        );
    }
}
