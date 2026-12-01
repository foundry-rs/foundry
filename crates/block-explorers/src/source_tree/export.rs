//! User-directed source exports.

use super::{SourceTree, destination_metadata, validate_destination};
use crate::{EtherscanError, Result};
use std::{
    collections::{HashMap, hash_map::Entry},
    fs,
    hash::Hash,
    io::{
        self, BufRead, BufReader,
        ErrorKind::{AlreadyExists, IsADirectory, NotADirectory, PermissionDenied},
        Write,
    },
    path::{Path, PathBuf},
};
use tempfile::{Builder, NamedTempFile, TempDir};

#[cfg(target_os = "linux")]
use rustix::fs::{Mode, OFlags, open};
#[cfg(target_os = "linux")]
use std::{
    io::ErrorKind::NotFound,
    os::{fd::AsRawFd, unix::fs::DirEntryExt},
};

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};

#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt;

/// Controls how [`SourceTree::export_to`] handles existing files.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ExportMode {
    /// Fail if any destination already exists.
    #[default]
    CreateNew,
    /// Allow existing regular files to be replaced.
    Overwrite,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExistingFile {
    Publish(ExportMode),
    SkipIdentical,
    WriteInPlace,
}

/// An error preparing or publishing an exported source file.
#[derive(Debug, thiserror::Error)]
pub enum ExportError {
    /// An explorer source failed the source tree's path checks.
    #[error(transparent)]
    Source(#[from] EtherscanError),
    /// A destination already exists where the export attempted to create a new file.
    #[error("source file already exists: {0:?}")]
    AlreadyExists(PathBuf),
    /// A destination has conflicting file types or is used by multiple entries.
    #[error("conflicting source destination: {0:?}")]
    Conflict(PathBuf),
    /// A filesystem operation for the indicated destination failed.
    #[error("cannot export {path:?}: {source}")]
    Io {
        /// The requested destination.
        path: PathBuf,
        /// The underlying filesystem error.
        source: io::Error,
    },
}

impl ExportError {
    fn at<E: Into<EtherscanError>>(path: &Path) -> impl Fn(E) -> Self {
        move |error| match error.into() {
            EtherscanError::IO(err) if err.kind() == NotADirectory => Self::Conflict(path.into()),
            EtherscanError::IO(source) => Self::Io { path: path.into(), source },
            error => Self::Source(error),
        }
    }

    fn io(path: &Path) -> impl Fn(io::Error) -> Self + Copy {
        move |source| Self::Io { path: path.into(), source }
    }
}

impl SourceTree {
    /// Exports sources into a new or existing directory using the same final names as
    /// [`Self::write_to`]. [`ExportMode::CreateNew`] is the default policy.
    ///
    /// Checks the whole batch for existing files, conflicting types, duplicate destinations and
    /// symlinks below `dir` before publishing the first file. The caller may pass a symlink to an
    /// existing directory as `dir`. If `dir` contains `..`, the path through the last `..` must
    /// already resolve. Files are published individually in entry order. A concurrent create-only
    /// export cannot replace a file that wins the race.
    ///
    /// [`ExportMode::Overwrite`] replaces an existing file with a new one instead of rewriting it
    /// in place, so it needs write access to the containing directory and other hard links keep
    /// the old contents. On Unix, new files use the usual creation permissions (0666 subject to
    /// the process umask), and replacements preserve the existing file's read, write and execute
    /// permission bits. Other metadata, such as ownership and extended attributes, is not carried
    /// over.
    ///
    /// On Unix, publishing a new file in either mode requires support for a no-replace rename
    /// or hard links. For example, on macOS exFAT volumes this can return [`ExportError::Io`].
    /// A publication error may leave created directories and earlier files in place. As with
    /// [`Self::write_to`], callers must control the output directory and its ancestors
    /// throughout the export.
    pub fn export_to(&self, dir: &Path, mode: ExportMode) -> Result<(), ExportError> {
        self.export(dir, ExistingFile::Publish(mode))
    }

    /// Creates missing sources, leaving byte-identical regular files untouched. A differing
    /// file found during preflight returns [`ExportError::AlreadyExists`] before any source is
    /// published. The filesystem and concurrency requirements of [`Self::export_to`] apply.
    pub fn export_missing(&self, dir: &Path) -> Result<(), ExportError> {
        self.export(dir, ExistingFile::SkipIdentical)
    }

    /// Creates missing sources and writes existing regular files in place after batch preflight.
    /// Updating an existing file requires write access to the file. Its other hard links see the
    /// update. A write error can leave that file partially updated. The caller must control the
    /// output directory and its ancestors throughout the export, as with [`Self::export_to`].
    pub fn export_in_place(&self, dir: &Path) -> Result<(), ExportError> {
        self.export(dir, ExistingFile::WriteInPlace)
    }

    fn export(&self, dir: &Path, existing_file: ExistingFile) -> Result<(), ExportError> {
        let dir = dir.components().as_path();
        let entries =
            self.output_paths().into_iter().zip(self.entries.iter().map(|e| e.contents.as_bytes()));
        let pending = existing_file.preflight(dir, entries)?;
        let mode = existing_file.publish_mode();
        fs::create_dir_all(dir).map_err(ExportError::io(dir))?;

        let files = &mut Builder::new();
        #[cfg(unix)]
        files.permissions(fs::Permissions::from_mode(0o666));
        for (path, contents) in pending {
            let destination = dir.join(&path);
            let io_error = ExportError::io(&destination);
            let Some(parent) = destination.parent() else { continue };
            let (.., existing) =
                validate_destination(dir, &path).map_err(ExportError::at(&destination))?;
            if existing_file == ExistingFile::SkipIdentical
                && matches_existing(&destination, existing, contents)?
            {
                continue;
            }
            if existing_file == ExistingFile::WriteInPlace
                && existing.is_some_and(|ty| ty.is_file())
            {
                fs::File::options()
                    .write(true)
                    .truncate(true)
                    .open(&destination)
                    .and_then(|mut file| file.write_all(contents))
                    .map_err(io_error)?;
                continue;
            }
            mode.check_file(&destination, existing)?;
            fs::create_dir_all(parent).map_err(io_error)?;
            // A replacement stays owner-only until persist copies the existing file's permissions.
            let file = if existing.is_some() {
                NamedTempFile::new_in(parent)
            } else {
                files.tempfile_in(parent)
            };
            let mut file = file.map_err(io_error)?;
            file.write_all(contents).map_err(io_error)?;
            let result = mode.persist(file, &destination);
            if existing_file == ExistingFile::SkipIdentical
                && matches!(result, Err(ExportError::AlreadyExists(_)))
            {
                let (.., winner) =
                    validate_destination(dir, &path).map_err(ExportError::at(&destination))?;
                if matches_existing(&destination, winner, contents)? {
                    continue;
                }
            }
            result?;
        }
        Ok(())
    }
}

impl ExistingFile {
    fn publish_mode(self) -> ExportMode {
        match self {
            Self::Publish(mode) => mode,
            Self::SkipIdentical | Self::WriteInPlace => ExportMode::CreateNew,
        }
    }

    fn preflight<'a>(
        self,
        dir: &Path,
        entries: impl Iterator<Item = (PathBuf, &'a [u8])>,
    ) -> Result<Vec<(PathBuf, &'a [u8])>, ExportError> {
        // Creating missing directories before `..` could reveal existing destinations.
        if let Some(parent) = dir.ancestors().find(|p| p.ends_with("..")) {
            fs::metadata(parent).map_err(ExportError::at(dir))?;
        }
        match fs::metadata(dir) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => return Err(ExportError::Conflict(dir.into())),
            Err(err) if err.kind() == io::ErrorKind::NotFound && !dir.is_symlink() => {}
            Err(err) => return Err(ExportError::at(dir)(err)),
        }

        let mut staging = HashMap::new();
        let mut existing_files = HashMap::new();
        let mut pending = Vec::new();
        for (path, contents) in entries {
            let destination = dir.join(&path);
            let (directory, suffix, file_type) =
                validate_destination(dir, &path).map_err(ExportError::at(&destination))?;
            let io_error = ExportError::io(&destination);
            let identical =
                self == Self::SkipIdentical && matches_existing(&destination, file_type, contents)?;
            if identical || (self == Self::WriteInPlace && file_type.is_some_and(|ty| ty.is_file()))
            {
                // The filesystem already resolves aliases for an existing file.
                let (expected, names) = existing_files
                    .entry(file_id(&destination).map_err(io_error)?)
                    .or_insert_with(|| (contents, Vec::<PathBuf>::new()));
                if *expected != contents {
                    return Err(ExportError::Conflict(destination));
                }
                for previous in names.iter() {
                    if previous == &destination
                        || !distinct_hard_links(previous, &destination).map_err(io_error)?
                    {
                        return Err(ExportError::Conflict(destination));
                    }
                }
                if !identical {
                    fs::File::options().write(true).open(&destination).map_err(io_error)?;
                    pending.push((path, contents));
                }
                names.push(destination);
                continue;
            }

            self.publish_mode().check_file(&destination, file_type)?;

            // Reserve names in a scratch directory on the target filesystem so case and Unicode
            // aliases follow its rules. Multiple spellings of one directory share a scratch tree.
            let (anchor, id) = existing_directory(&directory).map_err(io_error)?;
            let temp = match staging.entry(id) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => entry.insert(private_tempdir_in(anchor).map_err(io_error)?),
            };
            let staged = temp.path().join(suffix);
            let parent = staged.parent().expect("a reserved source has a file name");
            fs::create_dir_all(parent).and_then(|()| fs::File::create_new(&staged)).map_err(
                |source| match source.kind() {
                    AlreadyExists | NotADirectory | IsADirectory => {
                        ExportError::Conflict(destination.clone())
                    }
                    _ if staged.is_dir() => ExportError::Conflict(destination.clone()),
                    _ => io_error(source),
                },
            )?;
            pending.push((path, contents));
        }
        Ok(pending)
    }
}

impl ExportMode {
    fn persist(self, file: NamedTempFile, path: &Path) -> Result<(), ExportError> {
        let result = if self == Self::Overwrite
            && let Some(metadata) = destination_metadata(path).map_err(ExportError::at(path))?
        {
            self.check_file(path, Some(metadata.file_type()))?;
            #[cfg(unix)]
            file.as_file()
                .set_permissions(fs::Permissions::from_mode(metadata.mode() & 0o777))
                .map_err(ExportError::io(path))?;
            file.persist(path)
        } else {
            file.persist_noclobber(path)
        };
        result.map(drop).map_err(|err| match err.error.kind() {
            AlreadyExists => ExportError::AlreadyExists(path.into()),
            _ => ExportError::Io { path: path.into(), source: err.error },
        })
    }

    fn check_file(self, path: &Path, file_type: Option<fs::FileType>) -> Result<(), ExportError> {
        match file_type {
            Some(ty) if !ty.is_file() => Err(ExportError::Conflict(path.into())),
            Some(_) if self == Self::CreateNew => Err(ExportError::AlreadyExists(path.into())),
            _ => Ok(()),
        }
    }
}

fn matches_existing(
    path: &Path,
    file_type: Option<fs::FileType>,
    mut expected: &[u8],
) -> Result<bool, ExportError> {
    if !file_type.is_some_and(|ty| ty.is_file()) {
        return Ok(false);
    }
    let io_error = ExportError::io(path);
    let mut reader = BufReader::new(fs::File::open(path).map_err(io_error)?);
    loop {
        let chunk = reader.fill_buf().map_err(io_error)?;
        if chunk.is_empty() {
            return Ok(expected.is_empty());
        }
        let Some(rest) = expected.strip_prefix(chunk) else { return Ok(false) };
        expected = rest;
        let len = chunk.len();
        reader.consume(len);
    }
}

fn private_tempdir_in(parent: &Path) -> io::Result<TempDir> {
    let builder = &mut Builder::new();
    #[cfg(unix)]
    builder.permissions(fs::Permissions::from_mode(0o700));
    builder.tempdir_in(parent)
}

// The requested export root itself may have missing parents.
fn existing_directory(path: &Path) -> io::Result<(&Path, impl Eq + Hash + use<>)> {
    for ancestor in path.ancestors() {
        let dir = if ancestor.as_os_str().is_empty() { Path::new(".") } else { ancestor };
        match file_id(dir) {
            Ok(id) => return Ok((dir, id)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::ErrorKind::NotFound.into())
}

fn file_id(path: &Path) -> io::Result<impl Eq + Hash + use<>> {
    #[cfg(unix)]
    let id = fs::metadata(path).map(|metadata| (metadata.dev(), metadata.ino()));
    #[cfg(windows)]
    let id = {
        // Query identity without requesting data access, including for directories.
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        fs::File::options()
            .access_mode(0)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)
            .and_then(same_file::Handle::from_file)
    };
    #[cfg(not(any(unix, windows)))]
    let id = same_file::Handle::from_path(path);
    id
}

// Two names for the same file are distinct hard links only if they are separate directory entries.
fn distinct_hard_links(first: &Path, second: &Path) -> io::Result<bool> {
    let first = fs::canonicalize(first)?;
    let second = fs::canonicalize(second)?;
    if first == second {
        return Ok(false);
    }
    let first_parent = first.parent().expect("a source file has a parent");
    let second_parent = second.parent().expect("a source file has a parent");
    if file_id(first_parent)? != file_id(second_parent)? {
        return Ok(true);
    }
    let first_name = first.file_name().expect("a source file has a name");
    let second_name = second.file_name().expect("a source file has a name");
    if first_name == second_name {
        return Ok(false);
    }
    let probe_names = || {
        let scratch = private_tempdir_in(first_parent)?;
        fs::File::create_new(scratch.path().join(first_name))?;
        Ok(!scratch.path().join(second_name).try_exists()?)
    };
    // Some filesystems preserve the caller's spelling in canonical paths. Check the stored names.
    let entries = match fs::read_dir(first_parent) {
        Ok(entries) => entries,
        Err(err) if err.kind() == PermissionDenied => return probe_names(),
        Err(err) => return Err(err),
    };
    #[cfg(target_os = "linux")]
    let inode = fs::metadata(&first)?.ino();
    #[cfg(target_os = "linux")]
    let mut needs_probe = false;
    let mut found = 0;
    for entry in entries {
        let entry = entry?;
        let matches = [first_name, second_name].contains(&entry.file_name().as_os_str());
        #[cfg(target_os = "linux")]
        let matches = if !matches && entry.ino() == inode && !needs_probe {
            match matches_link_entry(&entry.path(), [&first, &second]) {
                Ok(matched) => matched,
                Err(err) if matches!(err.kind(), NotFound | PermissionDenied) => {
                    needs_probe = true;
                    false
                }
                Err(err) => return Err(err),
            }
        } else {
            matches
        };
        if matches {
            found += 1;
            if found == 2 {
                return Ok(true);
            }
        }
    }
    // Without procfs, try the writable-parent probe only if the stored names were inconclusive.
    #[cfg(target_os = "linux")]
    if needs_probe {
        return match probe_names() {
            Err(err)
                if matches!(err.kind(), PermissionDenied | io::ErrorKind::ReadOnlyFilesystem) =>
            {
                Ok(false)
            }
            result => result,
        };
    }
    Ok(false)
}

// Casefold lookups can keep the caller's spelling in realpath. Pin the directory entry while
// looking up each request so aliases share the same kernel dentry, even with a cold cache.
#[cfg(target_os = "linux")]
fn matches_link_entry(entry: &Path, requests: [&Path; 2]) -> io::Result<bool> {
    let open_link = |path: &Path| open(path, OFlags::PATH | OFlags::CLOEXEC, Mode::empty());
    let fd_path = |fd| fs::read_link(format!("/proc/self/fd/{fd}"));
    let entry = open_link(entry)?;
    let entry_path = fd_path(entry.as_raw_fd())?;
    for request in requests {
        let file = open_link(request)?;
        if fd_path(file.as_raw_fd())?.file_name() == entry_path.file_name() {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_only_persist_preserves_the_winning_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("A.sol");
        let mode = ExportMode::CreateNew;
        let mut pending = NamedTempFile::new_in(dir.path()).unwrap();
        pending.write_all(b"pending").unwrap();
        fs::write(&path, b"winner").unwrap();

        assert!(
            matches!(mode.persist(pending, &path), Err(ExportError::AlreadyExists(existing)) if existing == path)
        );
        assert_eq!(fs::read(path).unwrap(), b"winner");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn overwrite_persist_rejects_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("A.sol");
        let mode = ExportMode::Overwrite;
        fs::create_dir(&path).unwrap();

        let pending = NamedTempFile::new_in(dir.path()).unwrap();
        assert!(
            matches!(mode.persist(pending, &path), Err(ExportError::Conflict(existing)) if existing == path)
        );
        assert!(path.is_dir());
    }
}
