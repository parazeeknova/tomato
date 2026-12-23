use std::path::Path;

use thiserror::Error;

/// Exact filenames exempted from the `snake_case` requirement because they are
/// ecosystem or repository conventions.
const ALLOWED_FILENAMES: &[&str] = &[
    "Cargo.toml",
    "Cargo.lock",
    "Dockerfile",
    "LICENSE",
    "VERSION",
    "README.md",
    "AGENTS.md",
    "ARCHITECTURE.md",
    "CONTEXT.md",
    "CHANGELOG.md",
    "flake.nix",
    "flake.lock",
    "justfile",
    "Makefile",
    "rust-toolchain.toml",
    "rustfmt.toml",
    "clippy.toml",
    "deny.toml",
    "taplo.toml",
    "bacon.toml",
    "forge.toml",
    "compose.yaml",
    "docker-compose.yml",
    "nextest.toml",
    "config.toml",
    "pre-commit",
    "commit-msg",
    "prepare-commit-msg",
    "post-commit",
    ".gitignore",
    ".gitattributes",
    ".editorconfig",
    ".envrc",
    ".env.development",
    ".env.example",
    ".env",
];

/// Standard hidden directories exempted from `snake_case` segment checks.
const ALLOWED_DIRS: &[&str] = &[".cargo", ".config", ".githooks", ".github", ".sqlx"];

/// Error returned when a staged file path violates the `snake_case` convention.
#[derive(Debug, Error)]
#[error(
    "path '{path}' violates snake_case naming rule (offending segment: '{segment}')\n\
     rename to snake_case or add to the universal allowlist in tools/repo_hooks/src/naming.rs"
)]
pub(crate) struct NamingError {
    /// Repository-relative path.
    pub(crate) path: String,
    /// Specific file or directory segment that failed validation.
    pub(crate) segment: String,
}

fn is_snake_case_token(token: &str) -> bool {
    !token.is_empty()
        && token
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

fn is_valid_filename(name: &str) -> bool {
    if ALLOWED_FILENAMES.contains(&name) {
        return true;
    }

    // Split on first dot so extensions like `.rs`, `.sql`, `.tar.gz` are validated separately.
    let mut parts = name.split('.');
    let Some(stem) = parts.next() else {
        return false;
    };
    if !is_snake_case_token(stem) {
        return false;
    }

    parts.all(is_snake_case_token)
}

/// Validates that a repository-relative path uses `snake_case` across directories and filenames,
/// excluding standard ecosystem allowlist entries.
///
/// # Errors
///
/// Returns [`NamingError`] on the first offending segment.
pub(crate) fn validate_path(rel_path: &str) -> Result<(), NamingError> {
    let normalized = rel_path.replace('\\', "/");
    let path = Path::new(&normalized);
    let mut components: Vec<&str> = path
        .components()
        .filter_map(|c| c.as_os_str().to_str())
        .collect();

    let Some(file_name) = components.pop() else {
        return Ok(());
    };

    for dir in components {
        if ALLOWED_DIRS.contains(&dir) {
            continue;
        }
        if !is_snake_case_token(dir) {
            let segment = dir.to_owned();
            return Err(NamingError {
                path: normalized,
                segment,
            });
        }
    }

    if !is_valid_filename(file_name) {
        let segment = file_name.to_owned();
        return Err(NamingError {
            path: normalized,
            segment,
        });
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_snake_case_and_universal_files() {
        let valid = [
            "Cargo.toml",
            "AGENTS.md",
            "rust-toolchain.toml",
            ".githooks/pre-commit",
            ".githooks/commit-msg",
            ".githooks/run_hook",
            ".config/nextest.toml",
            ".cargo/config.toml",
            "migrations/0001_init.sql",
            "scripts/install_hooks.sh",
            "tools/repo_hooks/src/commit_msg.rs",
            "tests/integration/smoke_test.rs",
        ];

        for path in valid {
            assert!(validate_path(path).is_ok(), "expected '{path}' to be valid");
        }
    }

    #[test]
    fn rejects_non_snake_case_paths() {
        let invalid = [
            "src/MyHandler.rs",
            "src/order-service.rs",
            "src/camelCase/mod.rs",
            "scripts/install-hooks.sh",
            "docs/DesignDoc.md",
        ];

        for path in invalid {
            assert!(
                validate_path(path).is_err(),
                "expected '{path}' to be rejected"
            );
        }
    }
}
