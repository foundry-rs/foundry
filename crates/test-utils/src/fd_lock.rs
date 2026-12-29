//! File locking utilities.

use crate::util::pretty_err;
use std::{
    fs::{File, OpenOptions},
    path::Path,
};

pub use fd_lock::*;

/// Creates a new lock file at the given path.
pub fn new_lock(lock_path: impl AsRef<Path>) -> RwLock<File> {
    fn new_lock(lock_path: &Path) -> RwLock<File> {
        let lock_file = pretty_err(
            lock_path,
            OpenOptions::new().read(true).write(true).create(true).truncate(false).open(lock_path),
        );
        RwLock::new(lock_file)
    }
    new_lock(lock_path.as_ref())
}

/// Marks a lock file whose resource is initialized.
///
/// Change this together with the project template, so that existing copies are created again.
pub(crate) const LOCK_TOKEN: &[u8] = b"2";

pub(crate) fn lock_exists(lock_path: &Path) -> bool {
    std::fs::read(lock_path).is_ok_and(|b| b == LOCK_TOKEN)
}
