use std::fs;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use thiserror::Error;

/// Subdirectory inside `.git/` where hook binaries and check fingerprints live.
pub(crate) const CACHE_DIR_NAME: &str = "tomato_hooks_cache";

/// Errors produced while reading or writing hook cache metadata.
#[derive(Debug, Error)]
pub(crate) enum CacheError {
    /// Filesystem I/O failure.
    #[error("cache i/o error at {path}: {source}")]
    Io {
        /// Path accessed.
        path: PathBuf,
        /// Underlying OS error.
        #[source]
        source: std::io::Error,
    },
}

/// Computes a deterministic SHA-256 hex fingerprint from arbitrary key-value inputs.
#[must_use]
pub(crate) fn hash_inputs(inputs: &[&str]) -> String {
    let mut hasher = Sha256::new();
    for item in inputs {
        hasher.update(item.as_bytes());
        hasher.update([0u8]);
    }
    hex::encode(hasher.finalize())
}

fn cache_file(git_dir: &Path, name: &str) -> PathBuf {
    git_dir.join(CACHE_DIR_NAME).join(format!("{name}.sha256"))
}

/// Returns `true` if `fingerprint` matches the last passing cached run for `name`.
#[must_use]
pub(crate) fn is_cached(git_dir: &Path, name: &str, fingerprint: &str) -> bool {
    let path = cache_file(git_dir, name);
    fs::read_to_string(path).is_ok_and(|stored| stored.trim() == fingerprint)
}

/// Persists the passing `fingerprint` for `name` under `.git/tomato_hooks_cache/`.
///
/// # Errors
///
/// Returns [`CacheError::Io`] if creating the cache directory or writing fails.
pub(crate) fn store_cache(git_dir: &Path, name: &str, fingerprint: &str) -> Result<(), CacheError> {
    let path = cache_file(git_dir, name);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|source| CacheError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    fs::write(&path, format!("{fingerprint}\n")).map_err(|source| CacheError::Io { path, source })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_inputs_deterministically_and_order_sensitively() {
        let a = hash_inputs(&["rustc 1.103.0", "src/main.rs:abc"]);
        let b = hash_inputs(&["rustc 1.103.0", "src/main.rs:abc"]);
        let c = hash_inputs(&["src/main.rs:abc", "rustc 1.103.0"]);
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(a.len(), 64);
    }

    #[test]
    fn round_trips_cache_entries() -> Result<(), CacheError> {
        let dir = std::env::temp_dir().join(format!("tomato_hook_cache_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);

        let fp = hash_inputs(&["check", "v1"]);
        assert!(!is_cached(&dir, "quality", &fp));

        store_cache(&dir, "quality", &fp)?;
        assert!(is_cached(&dir, "quality", &fp));
        assert!(!is_cached(&dir, "quality", "other"));

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
