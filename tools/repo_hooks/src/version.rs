use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::{fmt, fs};

use thiserror::Error;
use toml_edit::{DocumentMut, Item};

/// Maximum digit value per minor/patch segment before carrying to the next segment.
const ROLLOVER_BASE: u64 = 10;

/// Base-10 rolling semantic version used by Tomato Live's per-commit versioning.
///
/// Progression rule:
/// `0.0.1` -> ... -> `0.0.9` -> `0.1.0` -> ... -> `0.9.9` -> `1.0.0`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct RepoVersion {
    /// Major version component.
    pub(crate) major: u64,
    /// Minor version component (rolls over to `major` after `9`).
    pub(crate) minor: u64,
    /// Patch version component (rolls over to `minor` after `9`).
    pub(crate) patch: u64,
}

impl RepoVersion {
    /// Creates a new [`RepoVersion`].
    #[must_use]
    pub(crate) const fn new(major: u64, minor: u64, patch: u64) -> Self {
        Self {
            major,
            minor,
            patch,
        }
    }

    /// Computes the next version using base-10 rollover (`0.0.9 -> 0.1.0`, `0.9.9 -> 1.0.0`).
    #[must_use]
    pub(crate) const fn next_commit_version(self) -> Self {
        let mut major = self.major;
        let mut minor = self.minor;
        let mut patch = self.patch.saturating_add(1);

        if patch >= ROLLOVER_BASE {
            patch = 0;
            minor = minor.saturating_add(1);
        }
        if minor >= ROLLOVER_BASE {
            minor = 0;
            major = major.saturating_add(1);
        }

        Self {
            major,
            minor,
            patch,
        }
    }
}

impl fmt::Display for RepoVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// Errors produced when parsing or updating version files.
#[derive(Debug, Error)]
pub(crate) enum VersionError {
    /// Invalid version string format.
    #[error("invalid version '{0}': expected MAJOR.MINOR.PATCH")]
    InvalidFormat(String),
    /// Filesystem I/O error.
    #[error("i/o error for {path}: {source}")]
    Io {
        /// File path being accessed.
        path: PathBuf,
        /// Underlying OS error.
        #[source]
        source: std::io::Error,
    },
    /// TOML parse error when updating `Cargo.toml` or `Cargo.lock`.
    #[error("failed to parse TOML: {0}")]
    TomlParse(#[from] toml_edit::TomlError),
    /// Missing expected version table/key in manifest.
    #[error("missing version field in {0}")]
    MissingManifestVersion(String),
}

impl FromStr for RepoVersion {
    type Err = VersionError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let trimmed = s.trim();
        let mut parts = trimmed.split('.');
        let (Some(maj_s), Some(min_s), Some(pat_s), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(VersionError::InvalidFormat(trimmed.to_owned()));
        };

        let major = maj_s
            .parse::<u64>()
            .map_err(|_| VersionError::InvalidFormat(trimmed.to_owned()))?;
        let minor = min_s
            .parse::<u64>()
            .map_err(|_| VersionError::InvalidFormat(trimmed.to_owned()))?;
        let patch = pat_s
            .parse::<u64>()
            .map_err(|_| VersionError::InvalidFormat(trimmed.to_owned()))?;

        Ok(Self::new(major, minor, patch))
    }
}

/// Reads and parses the repository `VERSION` file.
///
/// # Errors
///
/// Returns [`VersionError`] if reading or parsing fails.
pub(crate) fn read_version_file(path: &Path) -> Result<RepoVersion, VersionError> {
    let raw = fs::read_to_string(path).map_err(|source| VersionError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    RepoVersion::from_str(&raw)
}

/// Writes a [`RepoVersion`] to `VERSION` with a trailing newline.
///
/// # Errors
///
/// Returns [`VersionError::Io`] if writing fails.
pub(crate) fn write_version_file(path: &Path, version: RepoVersion) -> Result<(), VersionError> {
    let content = format!("{version}\n");
    fs::write(path, content).map_err(|source| VersionError::Io {
        path: path.to_path_buf(),
        source,
    })
}

/// Updates `[workspace.package].version` (and literal `[package].version` if present)
/// in a `Cargo.toml` document while preserving comments and formatting.
///
/// # Errors
///
/// Returns [`VersionError`] if the TOML fails to parse or lacks a version field.
pub(crate) fn update_cargo_toml(
    content: &str,
    new_version: RepoVersion,
) -> Result<String, VersionError> {
    let mut doc = content.parse::<DocumentMut>()?;
    let version_str = new_version.to_string();
    let ws_updated = if let Some(ws_pkg) = doc
        .get_mut("workspace")
        .and_then(Item::as_table_like_mut)
        .and_then(|t| t.get_mut("package"))
        .and_then(Item::as_table_like_mut)
        && ws_pkg.contains_key("version")
    {
        ws_pkg.insert("version", toml_edit::value(version_str.clone()));
        true
    } else {
        false
    };

    let pkg_updated = if let Some(pkg) = doc.get_mut("package").and_then(Item::as_table_like_mut)
        && let Some(ver_item) = pkg.get("version")
        && ver_item.is_str()
    {
        pkg.insert("version", toml_edit::value(version_str));
        true
    } else {
        false
    };

    if !ws_updated && !pkg_updated {
        return Err(VersionError::MissingManifestVersion(
            "Cargo.toml".to_owned(),
        ));
    }

    Ok(doc.to_string())
}

/// Updates only the specified local workspace package entries in `Cargo.lock`.
///
/// Returns `(updated_content, changed)`.
///
/// # Errors
///
/// Returns [`VersionError::TomlParse`] if `Cargo.lock` cannot be parsed.
pub(crate) fn update_cargo_lock(
    content: &str,
    package_names: &[&str],
    new_version: RepoVersion,
) -> Result<(String, bool), VersionError> {
    let mut doc = content.parse::<DocumentMut>()?;
    let target = new_version.to_string();
    let mut changed = false;

    if let Some(packages) = doc
        .get_mut("package")
        .and_then(Item::as_array_of_tables_mut)
    {
        for pkg in packages.iter_mut() {
            let name_matches = pkg
                .get("name")
                .and_then(Item::as_str)
                .is_some_and(|n| package_names.contains(&n));
            // Local workspace members never have a registry/git `source` field.
            let is_local = pkg.get("source").is_none();

            if name_matches && is_local {
                let current = pkg.get("version").and_then(Item::as_str);
                if current != Some(target.as_str()) {
                    pkg.insert("version", toml_edit::value(target.clone()));
                    changed = true;
                }
            }
        }
    }

    Ok((doc.to_string(), changed))
}

/// Updates all version-tracked files inside `repo_root` and returns the relative paths modified.
///
/// # Errors
///
/// Returns [`VersionError`] if any tracked file cannot be read, parsed, or written.
pub(crate) fn apply_version_update(
    repo_root: &Path,
    new_version: RepoVersion,
    local_packages: &[&str],
) -> Result<Vec<PathBuf>, VersionError> {
    let mut modified = Vec::new();

    let version_path = repo_root.join("VERSION");
    write_version_file(&version_path, new_version)?;
    modified.push(PathBuf::from("VERSION"));

    let cargo_toml_path = repo_root.join("Cargo.toml");
    if cargo_toml_path.is_file() {
        let raw = fs::read_to_string(&cargo_toml_path).map_err(|source| VersionError::Io {
            path: cargo_toml_path.clone(),
            source,
        })?;
        let updated = update_cargo_toml(&raw, new_version)?;
        if updated != raw {
            fs::write(&cargo_toml_path, updated).map_err(|source| VersionError::Io {
                path: cargo_toml_path,
                source,
            })?;
            modified.push(PathBuf::from("Cargo.toml"));
        }
    }

    let cargo_lock_path = repo_root.join("Cargo.lock");
    if cargo_lock_path.is_file() {
        let raw = fs::read_to_string(&cargo_lock_path).map_err(|source| VersionError::Io {
            path: cargo_lock_path.clone(),
            source,
        })?;
        let (updated, changed) = update_cargo_lock(&raw, local_packages, new_version)?;
        if changed {
            fs::write(&cargo_lock_path, updated).map_err(|source| VersionError::Io {
                path: cargo_lock_path,
                source,
            })?;
            modified.push(PathBuf::from("Cargo.lock"));
        }
    }

    Ok(modified)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rolls_over_patch_and_minor_in_base_ten() {
        assert_eq!(
            RepoVersion::new(0, 0, 1).next_commit_version(),
            RepoVersion::new(0, 0, 2)
        );
        assert_eq!(
            RepoVersion::new(0, 0, 8).next_commit_version(),
            RepoVersion::new(0, 0, 9)
        );
        assert_eq!(
            RepoVersion::new(0, 0, 9).next_commit_version(),
            RepoVersion::new(0, 1, 0)
        );
        assert_eq!(
            RepoVersion::new(0, 1, 9).next_commit_version(),
            RepoVersion::new(0, 2, 0)
        );
        assert_eq!(
            RepoVersion::new(0, 9, 8).next_commit_version(),
            RepoVersion::new(0, 9, 9)
        );
        assert_eq!(
            RepoVersion::new(0, 9, 9).next_commit_version(),
            RepoVersion::new(1, 0, 0)
        );
        assert_eq!(
            RepoVersion::new(1, 9, 9).next_commit_version(),
            RepoVersion::new(2, 0, 0)
        );
    }

    #[test]
    fn parses_valid_and_rejects_invalid_versions() {
        assert_eq!(
            "0.0.1\n".parse::<RepoVersion>().ok(),
            Some(RepoVersion::new(0, 0, 1))
        );
        assert_eq!(
            "1.4.9".parse::<RepoVersion>().ok(),
            Some(RepoVersion::new(1, 4, 9))
        );
        assert!("0.0".parse::<RepoVersion>().is_err());
        assert!("v0.0.1".parse::<RepoVersion>().is_err());
        assert!("0.0.1-alpha".parse::<RepoVersion>().is_err());
        assert!("1.2.3.4".parse::<RepoVersion>().is_err());
    }

    #[test]
    fn updates_workspace_cargo_toml_preserving_comments() -> Result<(), VersionError> {
        let input = r#"# Workspace manifest
[workspace]
members = ["."]

[workspace.package]
version = "0.0.1"
edition = "2024"

[package]
name = "tomato"
version.workspace = true
"#;
        let updated = update_cargo_toml(input, RepoVersion::new(0, 1, 0))?;
        assert!(updated.contains("# Workspace manifest"));
        assert!(updated.contains("version = \"0.1.0\""));
        assert!(updated.contains("version.workspace = true"));
        Ok(())
    }

    #[test]
    fn updates_only_local_entries_in_cargo_lock() -> Result<(), VersionError> {
        let input = r#"version = 4

[[package]]
name = "tomato"
version = "0.0.1"

[[package]]
name = "repo_hooks"
version = "0.0.1"

[[package]]
name = "tomato"
version = "9.9.9"
source = "registry+https://github.com/rust-lang/crates.io-index"
"#;
        let (updated, changed) =
            update_cargo_lock(input, &["tomato", "repo_hooks"], RepoVersion::new(0, 0, 2))?;
        assert!(changed);
        assert!(updated.contains("name = \"tomato\"\nversion = \"0.0.2\""));
        assert!(updated.contains("name = \"repo_hooks\"\nversion = \"0.0.2\""));
        assert!(updated.contains("version = \"9.9.9\"\nsource = "));
        Ok(())
    }
}
