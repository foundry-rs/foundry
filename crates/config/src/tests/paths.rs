use super::*;
use foundry_compilers::compilers::solc::Solc;
use similar_asserts::assert_eq;

#[cfg(windows)]
use foundry_compilers::utils::canonicalize;

#[test]
fn test_install_dir() {
    figment::Jail::expect_with(|jail| {
        let config = Config::load().unwrap();
        assert_eq!(config.install_lib_dir(), PathBuf::from("lib"));
        jail.create_file(
            "foundry.toml",
            r"
                [profile.default]
                libs = ['node_modules', 'lib']
            ",
        )?;
        let config = Config::load().unwrap();
        assert_eq!(config.install_lib_dir(), PathBuf::from("lib"));

        jail.create_file(
            "foundry.toml",
            r"
                [profile.default]
                libs = ['custom', 'node_modules', 'lib']
            ",
        )?;
        let config = Config::load().unwrap();
        assert_eq!(config.install_lib_dir(), PathBuf::from("custom"));

        Ok(())
    });
}

#[test]
fn test_default_test_path() {
    figment::Jail::expect_with(|_| {
        let config = Config::default();
        let paths_config = config.project_paths::<Solc>();
        assert_eq!(paths_config.tests, PathBuf::from(r"test"));
        Ok(())
    });
}

#[test]
fn test_custom_src_skips_directory_auto_detection() {
    figment::Jail::expect_with(|jail| {
        fs::create_dir(jail.directory().join("contracts")).unwrap();

        let config = Config { root: jail.directory().into(), ..Default::default() };
        let figment: Figment = config.into();
        let config = figment.extract::<Config>().unwrap();
        assert_eq!(config.src, PathBuf::from("contracts"));

        let config = Config {
            root: jail.directory().into(),
            src: "custom-src".into(),
            ..Default::default()
        };
        let figment: Figment = config.into();
        let config = figment.extract::<Config>().unwrap();
        assert_eq!(config.src, PathBuf::from("custom-src"));

        Ok(())
    });
}

#[test]
fn test_default_libs() {
    figment::Jail::expect_with(|jail| {
        let config = Config::load().unwrap();
        assert_eq!(config.libs, vec![PathBuf::from("lib")]);

        fs::create_dir_all(jail.directory().join("node_modules")).unwrap();
        let config = Config::load().unwrap();
        assert_eq!(config.libs, vec![PathBuf::from("node_modules")]);

        fs::create_dir_all(jail.directory().join("lib")).unwrap();
        let config = Config::load().unwrap();
        assert_eq!(config.libs, vec![PathBuf::from("lib"), PathBuf::from("node_modules")]);

        Ok(())
    });
}

#[test]
fn test_inheritance_from_default_test_path() {
    figment::Jail::expect_with(|jail| {
        jail.create_file(
            "foundry.toml",
            r#"
                [profile.default]
                test = "defaulttest"
                src  = "defaultsrc"
                libs = ['lib', 'node_modules']

                [profile.custom]
                src = "customsrc"
            "#,
        )?;

        let config = Config::load().unwrap();
        assert_eq!(config.src, PathBuf::from("defaultsrc"));
        assert_eq!(config.libs, vec![PathBuf::from("lib"), PathBuf::from("node_modules")]);

        jail.set_env("FOUNDRY_PROFILE", "custom");
        let config = Config::load().unwrap();
        assert_eq!(config.src, PathBuf::from("customsrc"));
        assert_eq!(config.test, PathBuf::from("defaulttest"));
        assert_eq!(config.libs, vec![PathBuf::from("lib"), PathBuf::from("node_modules")]);

        Ok(())
    });
}

#[test]
fn test_custom_test_path() {
    figment::Jail::expect_with(|jail| {
        jail.create_file(
            "foundry.toml",
            r#"
                [profile.default]
                test = "mytest"
            "#,
        )?;

        let config = Config::load().unwrap();
        let paths_config = config.project_paths::<Solc>();
        assert_eq!(paths_config.tests, PathBuf::from(r"mytest"));
        Ok(())
    });
}

#[test]
fn test_remappings() {
    figment::Jail::expect_with(|jail| {
        jail.create_file(
            "foundry.toml",
            r#"
                [profile.default]
                src = "some-source"
                out = "some-out"
                cache = true
            "#,
        )?;
        let config = Config::load().unwrap();
        assert!(config.remappings.is_empty());

        jail.create_file(
            "remappings.txt",
            r"
                file-ds-test/=lib/ds-test/
                file-other/=lib/other/
            ",
        )?;

        let config = Config::load().unwrap();
        assert_eq!(
            config.remappings,
            vec![
                Remapping::from_str("file-ds-test/=lib/ds-test/").unwrap().into(),
                Remapping::from_str("file-other/=lib/other/").unwrap().into(),
            ],
        );

        jail.set_env("DAPP_REMAPPINGS", "ds-test=lib/ds-test/\nother/=lib/other/");
        let config = Config::load().unwrap();

        assert_eq!(
            config.remappings,
            vec![
                // From environment (should have precedence over remapping.txt)
                Remapping::from_str("ds-test=lib/ds-test/").unwrap().into(),
                Remapping::from_str("other/=lib/other/").unwrap().into(),
                // From remapping.txt (should have less precedence than remapping.txt)
                Remapping::from_str("file-ds-test/=lib/ds-test/").unwrap().into(),
                Remapping::from_str("file-other/=lib/other/").unwrap().into(),
            ],
        );

        Ok(())
    });
}

#[test]
fn test_remappings_override() {
    figment::Jail::expect_with(|jail| {
        jail.create_file(
            "foundry.toml",
            r#"
                [profile.default]
                src = "some-source"
                out = "some-out"
                cache = true
            "#,
        )?;
        let config = Config::load().unwrap();
        assert!(config.remappings.is_empty());

        jail.create_file(
            "remappings.txt",
            r"
                ds-test/=lib/ds-test/
                other/=lib/other/
            ",
        )?;

        let config = Config::load().unwrap();
        assert_eq!(
            config.remappings,
            vec![
                Remapping::from_str("ds-test/=lib/ds-test/").unwrap().into(),
                Remapping::from_str("other/=lib/other/").unwrap().into(),
            ],
        );

        jail.set_env("DAPP_REMAPPINGS", "ds-test/=lib/ds-test/src/\nenv-lib/=lib/env-lib/");
        let config = Config::load().unwrap();

        // Remappings should now be:
        // - ds-test from environment (lib/ds-test/src/)
        // - other from remappings.txt (lib/other/)
        // - env-lib from environment (lib/env-lib/)
        assert_eq!(
            config.remappings,
            vec![
                Remapping::from_str("ds-test/=lib/ds-test/src/").unwrap().into(),
                Remapping::from_str("env-lib/=lib/env-lib/").unwrap().into(),
                Remapping::from_str("other/=lib/other/").unwrap().into(),
            ],
        );

        // contains additional remapping to the source dir
        assert_eq!(
            config.get_all_remappings().collect::<Vec<_>>(),
            vec![
                Remapping::from_str("ds-test/=lib/ds-test/src/").unwrap(),
                Remapping::from_str("env-lib/=lib/env-lib/").unwrap(),
                Remapping::from_str("other/=lib/other/").unwrap(),
            ],
        );

        Ok(())
    });
}

#[test]
fn test_can_update_libs() {
    figment::Jail::expect_with(|jail| {
        jail.create_file(
            "foundry.toml",
            r#"
                [profile.default]
                libs = ["node_modules"]
            "#,
        )?;

        let mut config = Config::load().unwrap();
        config.libs.push("libs".into());
        config.update_libs().unwrap();

        let config = Config::load().unwrap();
        assert_eq!(config.libs, vec![PathBuf::from("node_modules"), PathBuf::from("libs"),]);
        Ok(())
    });
}

#[test]
fn test_load_remappings() {
    figment::Jail::expect_with(|jail| {
        jail.create_file(
            "foundry.toml",
            r"
                [profile.default]
                remappings = ['nested/=lib/nested/']
            ",
        )?;

        let config = Config::load_with_root(jail.directory()).unwrap();
        assert_eq!(
            config.remappings,
            vec![Remapping::from_str("nested/=lib/nested/").unwrap().into()]
        );

        Ok(())
    });
}

#[test]
fn coverage_cache_protects_project_paths() {
    let directory = tempdir().unwrap();
    let root = directory.path().join("coverage");
    fs::create_dir(&root).unwrap();
    let mut config = Config::with_root(&root);
    config.cache_path = "..".into();
    assert!(config.coverage_cache_path().is_none());
    config.cache_path = "src".into();
    assert!(config.coverage_cache_path().is_none());
    config.cache_path = "cache".into();
    let cache = config.coverage_cache_path().unwrap();
    fs::create_dir_all(&cache).unwrap();
    fs::write(cache.join("user-data"), "preserve").unwrap();
    assert!(config.coverage_cache_path().is_none());
    fs::write(cache.join(Config::COVERAGE_CACHE_MARKER), "").unwrap();
    assert_eq!(config.coverage_cache_path(), Some(cache));
}

#[cfg(windows)]
#[test]
fn coverage_cache_uses_compiler_paths() {
    let directory = tempdir().unwrap();
    let mut config = Config::with_root(directory.path());
    config.cache_path = "custom-cache".into();
    config.out = "custom-out".into();
    let cache = config.coverage_cache_path().unwrap();
    fs::create_dir_all(&cache).unwrap();
    assert_eq!(cache.as_os_str(), canonicalize(&cache).unwrap().as_os_str());
    fs::write(cache.join(Config::COVERAGE_CACHE_MARKER), "").unwrap();
    assert_eq!(config.coverage_cache_path(), Some(cache));
}

#[cfg(unix)]
#[test]
fn coverage_cache_rejects_symlink_overlap() {
    let directory = tempdir().unwrap();
    let root = directory.path();
    fs::create_dir(root.join("src")).unwrap();
    std::os::unix::fs::symlink(root.join("src"), root.join("cache")).unwrap();
    let config = Config::with_root(root);
    assert!(config.coverage_cache_path().is_none());
}

#[test]
fn toml_root_does_not_override_project_root() {
    figment::Jail::expect_with(|jail| {
        jail.create_file(
            "foundry.toml",
            r#"
                [profile.default]
                root = "/elsewhere"

                [profile.ci]
                root = "/elsewhere-ci"

                [profile.fmt]

                [profile.root]

                [fmt]
                root = "/elsewhere-fmt"

                [rpc_endpoints]
                root = "https://example.com"
                "#,
        )?;
        let expected = Config::with_root(jail.directory()).root;

        let config = Config::load_with_root(jail.directory()).unwrap();
        assert_eq!(config.root, expected);
        assert!(
            config
                .warnings
                .iter()
                .any(|w| matches!(w, crate::Warning::UnknownKey { key, .. } if key == "root"))
        );
        assert!(config.rpc_endpoints.contains_key("root"));
        assert!(config.profiles.contains(&Profile::new("root")));

        for profile in ["ci", "fmt"] {
            jail.set_env("FOUNDRY_PROFILE", profile);
            let config = Config::load_with_root(jail.directory()).unwrap();
            assert_eq!(config.root, expected);
        }
        Ok(())
    });
}

#[test]
fn rpc_storage_caching_path_is_resolved_against_root() {
    figment::Jail::expect_with(|jail| {
        jail.create_file(
            "foundry.toml",
            r#"
                [profile.default]
                rpc_storage_caching = { chains = "all", endpoints = "all", path = "cache/rpc" }
            "#,
        )?;
        let loaded = Config::load().unwrap().sanitized();

        let dir = foundry_compilers::utils::canonicalize(jail.directory())
            .expect("Could not canonicalize jail path");
        assert_eq!(loaded.rpc_storage_caching.path, Some(dir.join("cache/rpc")));
        assert_eq!(loaded.warnings, vec![]);

        Ok(())
    });
}
