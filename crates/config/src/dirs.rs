//! Foundry directories and global cache management.

use crate::{
    Chain, Config,
    cache::{Cache, ChainCache},
};
use eyre::{ContextCompat, WrapErr};
use figment::providers::Env;
use std::{
    fs, io,
    path::{Path, PathBuf},
    str::FromStr,
};

impl Config {
    /// Returns the path to foundry's global TOML file: `~/.foundry/foundry.toml`.
    pub fn foundry_dir_toml() -> Option<PathBuf> {
        Self::foundry_dir().map(|p| p.join(Self::FILE_NAME))
    }

    /// Returns the path to foundry's config dir: `~/.foundry/`.
    pub fn foundry_dir() -> Option<PathBuf> {
        dirs::home_dir().map(|p| p.join(Self::FOUNDRY_DIR_NAME))
    }

    /// Returns the path to foundry's cache dir: `~/.foundry/cache`.
    pub fn foundry_cache_dir() -> Option<PathBuf> {
        Self::foundry_dir().map(|p| p.join("cache"))
    }

    /// Returns the path to foundry rpc cache dir: `~/.foundry/cache/rpc`.
    pub fn foundry_rpc_cache_dir() -> Option<PathBuf> {
        Some(Self::foundry_cache_dir()?.join("rpc"))
    }
    /// Returns the path to foundry chain's cache dir: `~/.foundry/cache/rpc/<chain>`
    pub fn foundry_chain_cache_dir(chain_id: impl Into<Chain>) -> Option<PathBuf> {
        Some(Self::foundry_rpc_cache_dir()?.join(chain_id.into().to_string()))
    }

    /// Returns the path to foundry's etherscan cache dir: `~/.foundry/cache/etherscan`.
    pub fn foundry_etherscan_cache_dir() -> Option<PathBuf> {
        Some(Self::foundry_cache_dir()?.join("etherscan"))
    }

    /// Returns the path to foundry's keystores dir: `~/.foundry/keystores`.
    pub fn foundry_keystores_dir() -> Option<PathBuf> {
        Some(Self::foundry_dir()?.join("keystores"))
    }

    /// Returns the path to foundry's etherscan cache dir for `chain_id`:
    /// `~/.foundry/cache/etherscan/<chain>`
    pub fn foundry_etherscan_chain_cache_dir(chain_id: impl Into<Chain>) -> Option<PathBuf> {
        Some(Self::foundry_etherscan_cache_dir()?.join(chain_id.into().to_string()))
    }

    /// Returns the path to the cache dir of the `block` on the `chain`:
    /// `~/.foundry/cache/rpc/<chain>/<block>`
    pub fn foundry_block_cache_dir(chain_id: impl Into<Chain>, block: u64) -> Option<PathBuf> {
        Some(Self::foundry_chain_cache_dir(chain_id)?.join(format!("{block}")))
    }

    /// Returns the path to the cache file of the `block` on the `chain`:
    /// `~/.foundry/cache/rpc/<chain>/<block>/storage.json`
    pub fn foundry_block_cache_file(chain_id: impl Into<Chain>, block: u64) -> Option<PathBuf> {
        Some(Self::foundry_block_cache_dir(chain_id, block)?.join("storage.json"))
    }

    /// Returns the path to `foundry`'s data directory inside the user's data directory.
    ///
    /// | Platform | Value                                         | Example                                          |
    /// | -------  | --------------------------------------------- | ------------------------------------------------ |
    /// | Linux    | `$XDG_CONFIG_HOME` or `$HOME`/.config/foundry | /home/alice/.config/foundry                      |
    /// | macOS    | `$HOME`/Library/Application Support/foundry   | /Users/Alice/Library/Application Support/foundry |
    /// | Windows  | `{FOLDERID_RoamingAppData}/foundry`           | C:\Users\Alice\AppData\Roaming/foundry           |
    pub fn data_dir() -> eyre::Result<PathBuf> {
        let path = dirs::data_dir().wrap_err("Failed to find data directory")?.join("foundry");
        std::fs::create_dir_all(&path).wrap_err("Failed to create module directory")?;
        Ok(path)
    }

    /// Returns the path to the `foundry.toml` file, the file is searched for in
    /// the current working directory and all parent directories until the root,
    /// and the first hit is used.
    ///
    /// If this search comes up empty, then it checks if a global `foundry.toml` exists at
    /// `~/.foundry/foundry.toml`, see [`Self::foundry_dir_toml`].
    pub fn find_config_file() -> Option<PathBuf> {
        fn find(path: &Path) -> Option<PathBuf> {
            if path.is_absolute() {
                return path.is_file().then(|| path.to_path_buf());
            }
            let cwd = std::env::current_dir().ok()?;
            let mut cwd = cwd.as_path();
            loop {
                let file_path = cwd.join(path);
                if file_path.is_file() {
                    return Some(file_path);
                }
                cwd = cwd.parent()?;
            }
        }
        find(Env::var_or("FOUNDRY_CONFIG", Self::FILE_NAME).as_ref())
            .or_else(|| Self::foundry_dir_toml().filter(|p| p.exists()))
    }

    /// Clears the foundry cache.
    ///
    /// Returns warnings for any non-fatal deletion failures.
    pub fn clean_foundry_cache() -> eyre::Result<Vec<String>> {
        let path = Self::foundry_cache_dir().wrap_err("failed to get foundry_cache_dir")?;
        Ok(Self::remove_cache_dir(&path, "foundry cache"))
    }

    /// Clears the foundry cache for `chain`.
    ///
    /// Returns warnings for any non-fatal deletion failures.
    pub fn clean_foundry_chain_cache(chain: Chain) -> eyre::Result<Vec<String>> {
        let path = Self::foundry_chain_cache_dir(chain)
            .wrap_err("failed to get foundry_chain_cache_dir")?;
        Ok(Self::remove_cache_dir(&path, format_args!("foundry cache for chain {chain}")))
    }

    /// Clears the foundry cache for `chain` and `block`.
    ///
    /// Returns warnings for any non-fatal deletion failures.
    pub fn clean_foundry_block_cache(chain: Chain, block: u64) -> eyre::Result<Vec<String>> {
        let path = Self::foundry_block_cache_dir(chain, block)
            .wrap_err("failed to get foundry_block_cache_dir")?;
        Ok(Self::remove_cache_dir(
            &path,
            format_args!("foundry cache for chain {chain} block {block}"),
        ))
    }

    /// Clears the foundry etherscan cache.
    ///
    /// Returns warnings for any non-fatal deletion failures.
    pub fn clean_foundry_etherscan_cache() -> eyre::Result<Vec<String>> {
        let path = Self::foundry_etherscan_cache_dir()
            .wrap_err("failed to get foundry_etherscan_cache_dir")?;
        Ok(Self::remove_cache_dir(&path, "foundry etherscan cache"))
    }

    /// Clears the foundry etherscan cache for `chain`.
    ///
    /// Returns warnings for any non-fatal deletion failures.
    pub fn clean_foundry_etherscan_chain_cache(chain: Chain) -> eyre::Result<Vec<String>> {
        let path = Self::foundry_etherscan_chain_cache_dir(chain).wrap_err_with(|| {
            format!("failed to get foundry_etherscan_cache_dir for chain: {chain}")
        })?;
        Ok(Self::remove_cache_dir(&path, format_args!("foundry etherscan cache for chain {chain}")))
    }

    fn remove_cache_dir(path: &Path, cache: impl std::fmt::Display) -> Vec<String> {
        if let Err(err) = fs::remove_dir_all(path)
            && err.kind() != io::ErrorKind::NotFound
        {
            return vec![format!("failed to remove {cache} at {}: {err}", path.display())];
        }
        Vec::new()
    }

    /// List the data in the foundry cache.
    pub fn list_foundry_cache() -> eyre::Result<Cache> {
        if let Some(cache_dir) = Self::foundry_rpc_cache_dir() {
            let mut cache = Cache { chains: vec![] };
            let Some(entries) = Self::ignore_not_found(cache_dir.read_dir())? else {
                return Ok(cache);
            };
            for entry in entries {
                let Some(entry) = Self::ignore_not_found(entry)? else {
                    continue;
                };
                let Some(metadata) = Self::ignore_not_found(fs::metadata(entry.path()))? else {
                    continue;
                };
                if !metadata.is_dir() {
                    continue;
                }
                if let Ok(chain) = Chain::from_str(&entry.file_name().to_string_lossy()) {
                    cache.chains.push(Self::list_foundry_chain_cache(chain)?);
                }
            }
            Ok(cache)
        } else {
            eyre::bail!("failed to get foundry_cache_dir");
        }
    }

    /// List the cached data for `chain`.
    pub fn list_foundry_chain_cache(chain: Chain) -> eyre::Result<ChainCache> {
        let block_explorer_data_size = match Self::foundry_etherscan_chain_cache_dir(chain) {
            Some(cache_dir) => Self::get_cached_block_explorer_data(&cache_dir)?,
            None => {
                warn!(target: "foundry_config", "failed to access foundry_etherscan_chain_cache_dir");
                0
            }
        };

        if let Some(cache_dir) = Self::foundry_chain_cache_dir(chain) {
            let blocks = Self::get_cached_blocks(&cache_dir)?;
            Ok(ChainCache {
                name: chain.to_string(),
                blocks,
                block_explorer: block_explorer_data_size,
            })
        } else {
            eyre::bail!("failed to get foundry_chain_cache_dir");
        }
    }

    /// The path provided to this function should point to a cached chain folder.
    fn get_cached_blocks(chain_path: &Path) -> eyre::Result<Vec<(String, u64)>> {
        let mut blocks = vec![];
        let Some(entries) = Self::ignore_not_found(chain_path.read_dir())? else {
            return Ok(blocks);
        };
        for block in entries {
            let Some(block) = Self::ignore_not_found(block)? else {
                continue;
            };
            if let Some(block) = Self::get_cached_block(block)? {
                blocks.push(block);
            }
        }
        Ok(blocks)
    }

    fn get_cached_block(block: fs::DirEntry) -> eyre::Result<Option<(String, u64)>> {
        let file_name = block.file_name();
        let path = block.path();
        let Some(metadata) = Self::ignore_not_found(fs::symlink_metadata(&path))? else {
            return Ok(None);
        };
        let size = if metadata.is_dir() {
            let Some(cache_files) = Self::ignore_not_found(path.read_dir())? else {
                return Ok(None);
            };
            let mut size = 0;
            for cache_file in cache_files {
                let Some(cache_file) = Self::ignore_not_found(cache_file)? else {
                    continue;
                };
                size += Self::get_cache_file_size(cache_file)?.unwrap_or_default();
            }
            if size == 0 {
                return Ok(None);
            }
            size
        } else if metadata.is_file() && file_name.to_string_lossy().chars().all(char::is_numeric) {
            metadata.len()
        } else {
            return Ok(None);
        };
        Ok(Some((file_name.to_string_lossy().into_owned(), size)))
    }

    fn get_cache_file_size(cache_file: fs::DirEntry) -> eyre::Result<Option<u64>> {
        let Some(metadata) = Self::ignore_not_found(fs::symlink_metadata(cache_file.path()))?
        else {
            return Ok(None);
        };
        let cache_file_name = cache_file.file_name();
        let cache_file_name = cache_file_name.to_string_lossy();
        if !metadata.is_file()
            || (cache_file_name != "storage.json"
                && !cache_file_name
                    .strip_prefix("storage-")
                    .and_then(|name| name.strip_suffix(".json"))
                    .is_some_and(|hash| {
                        hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit())
                    }))
        {
            return Ok(None);
        }
        Ok(Some(metadata.len()))
    }

    /// The path provided to this function should point to the etherscan cache for a chain.
    fn get_cached_block_explorer_data(chain_path: &Path) -> eyre::Result<u64> {
        let Some(entries) = Self::ignore_not_found(fs::read_dir(chain_path))? else {
            return Ok(0);
        };
        Self::get_cached_dir_size(entries)
    }

    fn get_cached_dir_size(entries: fs::ReadDir) -> eyre::Result<u64> {
        let mut size = 0;
        for entry in entries {
            let Some(entry) = Self::ignore_not_found(entry)? else {
                continue;
            };
            size += Self::get_cached_entry_size(entry)?.unwrap_or_default();
        }
        Ok(size)
    }

    fn get_cached_entry_size(entry: fs::DirEntry) -> eyre::Result<Option<u64>> {
        let path = entry.path();
        let Some(metadata) = Self::ignore_not_found(fs::symlink_metadata(&path))? else {
            return Ok(None);
        };
        if metadata.is_dir() {
            let Some(entries) = Self::ignore_not_found(fs::read_dir(&path))? else {
                return Ok(None);
            };
            Ok(Some(Self::get_cached_dir_size(entries)?))
        } else {
            Ok(Some(metadata.len()))
        }
    }

    /// Treats cache entries removed during enumeration as absent.
    fn ignore_not_found<T>(result: io::Result<T>) -> eyre::Result<Option<T>> {
        match result {
            Ok(value) => Ok(Some(value)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use similar_asserts::assert_eq;
    use std::{fs::File, io::Write};
    use tempfile::tempdir;

    #[test]
    fn list_cached_blocks() -> eyre::Result<()> {
        fn fake_block_cache(chain_path: &Path, block_number: &str, size_bytes: usize) {
            let block_path = chain_path.join(block_number);
            fs::create_dir(block_path.as_path()).unwrap();
            let file_path = block_path.join("storage.json");
            let mut file = File::create(file_path).unwrap();
            writeln!(file, "{}", vec![' '; size_bytes - 1].iter().collect::<String>()).unwrap();
        }

        fn fake_endpoint_block_cache(
            chain_path: &Path,
            block_number: &str,
            endpoint: &str,
            size_bytes: usize,
        ) {
            let block_path = chain_path.join(block_number);
            let file_path = block_path.join(format!("storage-{endpoint}.json"));
            let mut file = File::create(file_path).unwrap();
            writeln!(file, "{}", vec![' '; size_bytes - 1].iter().collect::<String>()).unwrap();
        }

        fn fake_block_cache_block_path_as_file(
            chain_path: &Path,
            block_number: &str,
            size_bytes: usize,
        ) {
            let block_path = chain_path.join(block_number);
            let mut file = File::create(block_path).unwrap();
            writeln!(file, "{}", vec![' '; size_bytes - 1].iter().collect::<String>()).unwrap();
        }

        let chain_dir = tempdir()?;

        fake_block_cache(chain_dir.path(), "1", 100);
        fake_endpoint_block_cache(
            chain_dir.path(),
            "1",
            "0000000000000000000000000000000000000000000000000000000000000000",
            50,
        );
        fake_endpoint_block_cache(chain_dir.path(), "1", "backup", 75);
        fake_block_cache(chain_dir.path(), "2", 500);
        fake_block_cache_block_path_as_file(chain_dir.path(), "3", 900);
        // Pollution file that should not show up in the cached block
        let mut pol_file = File::create(chain_dir.path().join("pol.txt")).unwrap();
        writeln!(pol_file, "{}", [' '; 10].iter().collect::<String>()).unwrap();

        let result = Config::get_cached_blocks(chain_dir.path())?;

        assert_eq!(result.len(), 3);
        let block1 = &result.iter().find(|x| x.0 == "1").unwrap();
        let block2 = &result.iter().find(|x| x.0 == "2").unwrap();
        let block3 = &result.iter().find(|x| x.0 == "3").unwrap();

        assert_eq!(block1.0, "1");
        assert_eq!(block1.1, 150);
        assert_eq!(block2.0, "2");
        assert_eq!(block2.1, 500);
        assert_eq!(block3.0, "3");
        assert_eq!(block3.1, 900);

        chain_dir.close()?;
        Ok(())
    }

    #[test]
    fn list_cached_blocks_ignores_removed_entries() -> eyre::Result<()> {
        let chain_dir = tempdir()?;
        let block_path = chain_dir.path().join("1");
        fs::create_dir(&block_path)?;
        File::create(block_path.join("storage.json"))?;

        let block = fs::read_dir(chain_dir.path())?.next().unwrap()?;
        let cache_file = fs::read_dir(&block_path)?.next().unwrap()?;
        fs::remove_dir_all(block_path)?;

        assert!(Config::get_cached_block(block)?.is_none());
        assert!(Config::get_cache_file_size(cache_file)?.is_none());
        Ok(())
    }

    #[test]
    fn ignore_not_found_propagates_other_errors() {
        assert!(
            Config::ignore_not_found::<()>(Err(io::Error::from(io::ErrorKind::NotFound)))
                .unwrap()
                .is_none()
        );

        let err =
            Config::ignore_not_found::<()>(Err(io::Error::from(io::ErrorKind::PermissionDenied)))
                .unwrap_err();
        assert_eq!(
            err.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    #[test]
    fn cache_listing_propagates_not_a_directory() -> eyre::Result<()> {
        let cache_file = tempfile::NamedTempFile::new()?;

        let err = Config::get_cached_blocks(cache_file.path()).unwrap_err();
        assert_eq!(err.downcast_ref::<io::Error>().unwrap().kind(), io::ErrorKind::NotADirectory);

        let err = Config::get_cached_block_explorer_data(cache_file.path()).unwrap_err();
        assert_eq!(err.downcast_ref::<io::Error>().unwrap().kind(), io::ErrorKind::NotADirectory);
        Ok(())
    }

    #[test]
    fn list_cached_blocks_uses_replaced_entry_type() -> eyre::Result<()> {
        let chain_dir = tempdir()?;
        let block_path = chain_dir.path().join("1");
        File::create(&block_path)?;
        let block = fs::read_dir(chain_dir.path())?.next().unwrap()?;

        fs::remove_file(&block_path)?;
        fs::create_dir(&block_path)?;
        fs::write(block_path.join("storage.json"), [0; 10])?;

        assert_eq!(Config::get_cached_block(block)?, Some(("1".to_string(), 10)));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn list_cached_blocks_ignores_symlinks() -> eyre::Result<()> {
        let chain_dir = tempdir()?;
        let target_dir = tempdir()?;
        fs::write(target_dir.path().join("storage.json"), [0; 10])?;
        std::os::unix::fs::symlink(target_dir.path(), chain_dir.path().join("1"))?;

        let block_path = chain_dir.path().join("2");
        fs::create_dir(&block_path)?;
        let target_file = tempfile::NamedTempFile::new()?;
        fs::write(target_file.path(), [0; 10])?;
        std::os::unix::fs::symlink(target_file.path(), block_path.join("storage.json"))?;

        assert!(Config::get_cached_blocks(chain_dir.path())?.is_empty());
        Ok(())
    }

    #[test]
    fn list_etherscan_cache_ignores_removed_entries() -> eyre::Result<()> {
        let cache_dir = tempdir()?;
        let sources_path = cache_dir.path().join("sources");
        fs::create_dir(&sources_path)?;
        File::create(sources_path.join("metadata.json"))?;

        let sources = fs::read_dir(cache_dir.path())?.next().unwrap()?;
        let metadata = fs::read_dir(&sources_path)?.next().unwrap()?;
        fs::remove_dir_all(sources_path)?;

        assert!(Config::get_cached_entry_size(sources)?.is_none());
        assert!(Config::get_cached_entry_size(metadata)?.is_none());
        Ok(())
    }

    #[test]
    fn list_etherscan_cache() -> eyre::Result<()> {
        fn fake_etherscan_cache(chain_path: &Path, address: &str, size_bytes: usize) {
            let metadata_path = chain_path.join("sources");
            let abi_path = chain_path.join("abi");
            let _ = fs::create_dir(metadata_path.as_path());
            let _ = fs::create_dir(abi_path.as_path());

            let metadata_file_path = metadata_path.join(address);
            let mut metadata_file = File::create(metadata_file_path).unwrap();
            writeln!(metadata_file, "{}", vec![' '; size_bytes / 2 - 1].iter().collect::<String>())
                .unwrap();

            let abi_file_path = abi_path.join(address);
            let mut abi_file = File::create(abi_file_path).unwrap();
            writeln!(abi_file, "{}", vec![' '; size_bytes / 2 - 1].iter().collect::<String>())
                .unwrap();
        }

        let chain_dir = tempdir()?;

        fake_etherscan_cache(chain_dir.path(), "1", 100);
        fake_etherscan_cache(chain_dir.path(), "2", 500);

        let result = Config::get_cached_block_explorer_data(chain_dir.path())?;

        assert_eq!(result, 600);

        chain_dir.close()?;
        Ok(())
    }
}
