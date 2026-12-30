use std::{
    fmt::Debug,
    ops::{Deref, DerefMut},
};

use semver::{BuildMetadata, Version, VersionReq};

/// Build metadata that identifies the solc releases from svm as the compiler of restricted files,
/// which keeps their jobs apart from a configured compiler that reports the same version.
pub const SVM_BUILD: &str = "svm";

/// Returns the version of a solc release that builds restricted files, which ends its build
/// metadata with [`SVM_BUILD`].
pub fn svm_tagged(version: Version) -> Version {
    let build = match version.build.as_str() {
        "" => SVM_BUILD.to_string(),
        build => format!("{build}.{SVM_BUILD}"),
    };
    Version { build: BuildMetadata::new(&build).expect("valid build metadata"), ..version }
}

/// Returns the solc release that `version` names if [`svm_tagged`] tagged it.
pub fn svm_untagged(version: &Version) -> Option<Version> {
    let build = match version.build.as_str().strip_suffix(SVM_BUILD)? {
        "" => "",
        build => build.strip_suffix('.')?,
    };
    Some(Version { build: BuildMetadata::new(build).ok()?, ..version.clone() })
}

/// Abstraction over set of restrictions for given [`crate::Compiler::Settings`].
pub trait CompilerSettingsRestrictions: Copy + Debug + Sync + Send + Clone + Default {
    /// Combines this restriction with another one. Returns `None` if restrictions are incompatible.
    #[must_use]
    fn merge(self, other: Self) -> Option<Self>;
}

/// Combines [CompilerSettingsRestrictions] with a restrictions on compiler versions for a given
/// source file.
#[derive(Debug, Clone, Default)]
pub struct RestrictionsWithVersion<T> {
    pub version: Option<VersionReq>,
    /// The compiler that builds the file instead of the project's, identified by the end of the
    /// build metadata of its versions, or [`SVM_BUILD`] for solc releases, see
    /// [`crate::Compiler::restricted_versions`].
    pub compiler: Option<BuildMetadata>,
    pub restrictions: T,
}

impl<T: CompilerSettingsRestrictions> RestrictionsWithVersion<T> {
    /// Tries to merge the given restrictions with the other [`RestrictionsWithVersion`]. Returns
    /// `None` if restrictions are incompatible.
    pub fn merge(mut self, other: Self) -> Option<Self> {
        if let Some(version) = other.version {
            if let Some(self_version) = self.version.as_mut() {
                self_version.comparators.extend(version.comparators);
            } else {
                self.version = Some(version);
            }
        }
        match (&self.compiler, other.compiler) {
            (Some(compiler), Some(other)) if *compiler != other => return None,
            (_, Some(other)) => self.compiler = Some(other),
            _ => {}
        }
        self.restrictions = self.restrictions.merge(other.restrictions)?;
        Some(self)
    }
}

impl<T> Deref for RestrictionsWithVersion<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.restrictions
    }
}

impl<T> DerefMut for RestrictionsWithVersion<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.restrictions
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The tag keeps a release's own build metadata, which svm prereleases have, and other
    // compilers' versions aren't tagged.
    #[test]
    fn svm_tag_round_trips() {
        for version in ["0.7.6", "0.9.0-pre.1+commit.abcdef12"] {
            let version = Version::parse(version).unwrap();
            assert_eq!(svm_untagged(&svm_tagged(version.clone())), Some(version));
        }
        let solar = Version::parse("0.8.30+commit.3a70399.solar.0.2.0").unwrap();
        assert_eq!(svm_untagged(&solar), None);
    }
}
