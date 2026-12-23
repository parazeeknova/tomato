#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::{env, fs};

use thiserror::Error;

use crate::cache::{self, CacheError};
use crate::commit_msg::{self, CommitMsgError};
use crate::naming::{self, NamingError};
use crate::version::{self, RepoVersion, VersionError};

/// Workspace package names whose local `Cargo.lock` entries track the repo version.
const LOCAL_PACKAGES: &[&str] = &["tomato", "repo_hooks"];

/// Cache key name for the combined fmt + clippy + unit test check.
const QUALITY_CACHE_KEY: &str = "quality_gate";

/// Errors produced during git hook execution.
#[derive(Debug, Error)]
pub(crate) enum RunnerError {
    /// Failed to spawn or wait on an external command.
    #[error("failed to execute `{cmd}`: {source}")]
    CommandSpawn {
        /// Command description.
        cmd: String,
        /// Underlying OS error.
        #[source]
        source: std::io::Error,
    },
    /// External command exited with non-zero status.
    #[error("command failed ({cmd}): {detail}")]
    CommandFailed {
        /// Command description.
        cmd: String,
        /// Captured detail or exit status.
        detail: String,
    },
    /// Filesystem I/O failure.
    #[error("i/o error at {path}: {source}")]
    Io {
        /// File path.
        path: PathBuf,
        /// Underlying OS error.
        #[source]
        source: std::io::Error,
    },
    /// Naming convention violation.
    #[error(transparent)]
    Naming(#[from] NamingError),
    /// Commit message convention violation.
    #[error(transparent)]
    CommitMsg(#[from] CommitMsgError),
    /// Version parse or update error.
    #[error(transparent)]
    Version(#[from] VersionError),
    /// Cache read/write error.
    #[error(transparent)]
    Cache(#[from] CacheError),
}

fn run_capture(cwd: &Path, program: &str, args: &[&str]) -> Result<String, RunnerError> {
    let cmd_desc = format!("{program} {}", args.join(" "));
    let output = Command::new(program)
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|source| RunnerError::CommandSpawn {
            cmd: cmd_desc.clone(),
            source,
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let detail = if stderr.is_empty() {
            format!("exit status {}", output.status)
        } else {
            stderr
        };
        return Err(RunnerError::CommandFailed {
            cmd: cmd_desc,
            detail,
        });
    }

    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn run_inherited(cwd: &Path, program: &str, args: &[&str]) -> Result<(), RunnerError> {
    let cmd_desc = format!("{program} {}", args.join(" "));
    let status = Command::new(program)
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .map_err(|source| RunnerError::CommandSpawn {
            cmd: cmd_desc.clone(),
            source,
        })?;

    if !status.success() {
        return Err(RunnerError::CommandFailed {
            cmd: cmd_desc,
            detail: format!("exit status {status}"),
        });
    }

    Ok(())
}

fn repo_root(cwd: &Path) -> Result<PathBuf, RunnerError> {
    let root = run_capture(cwd, "git", &["rev-parse", "--show-toplevel"])?;
    Ok(PathBuf::from(root))
}

fn git_dir(root: &Path) -> Result<PathBuf, RunnerError> {
    let raw = run_capture(root, "git", &["rev-parse", "--git-dir"])?;
    let path = PathBuf::from(raw);
    if path.is_absolute() {
        Ok(path)
    } else {
        Ok(root.join(path))
    }
}

fn is_merge_or_rebase(git_dir_path: &Path) -> bool {
    git_dir_path.join("MERGE_HEAD").exists()
        || git_dir_path.join("rebase-merge").exists()
        || git_dir_path.join("rebase-apply").exists()
        || git_dir_path.join("CHERRY_PICK_HEAD").exists()
}

fn staged_files(root: &Path, diff_filter: &str) -> Result<Vec<String>, RunnerError> {
    let filter_arg = format!("--diff-filter={diff_filter}");
    let out = run_capture(
        root,
        "git",
        &["diff", "--cached", "--name-only", &filter_arg],
    )?;
    Ok(out
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect())
}

fn unstaged_files(root: &Path) -> Result<BTreeSet<String>, RunnerError> {
    let out = run_capture(root, "git", &["diff", "--name-only"])?;
    Ok(out
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect())
}

fn is_rs_file(path: &str) -> bool {
    Path::new(path)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("rs"))
}

fn is_rust_or_manifest(path: &str) -> bool {
    is_rs_file(path)
        || path.ends_with("Cargo.toml")
        || path == "Cargo.lock"
        || path == "rustfmt.toml"
        || path == "clippy.toml"
        || path == "rust-toolchain.toml"
}

fn read_git_blob_version(root: &Path, rev_spec: &str) -> Option<RepoVersion> {
    run_capture(root, "git", &["show", rev_spec])
        .ok()
        .and_then(|raw| raw.parse::<RepoVersion>().ok())
}

fn quality_fingerprint(root: &Path) -> Result<String, RunnerError> {
    let rustc_ver = run_capture(root, "rustc", &["--version"])?;
    // Hash git index entries for all Rust/TOML config files (fast & immune to untracked noise).
    let index_listing = run_capture(
        root,
        "git",
        &[
            "ls-files",
            "-s",
            "--",
            "*.rs",
            "Cargo.toml",
            "Cargo.lock",
            "**/Cargo.toml",
            "rustfmt.toml",
            "clippy.toml",
            "rust-toolchain.toml",
        ],
    )?;
    Ok(cache::hash_inputs(&[&rustc_ver, &index_listing]))
}

fn maybe_format_and_stage(root: &Path, staged: &[String]) -> Result<(), RunnerError> {
    let staged_rs: Vec<&str> = staged
        .iter()
        .map(String::as_str)
        .filter(|p| is_rs_file(p))
        .collect();

    if staged_rs.is_empty() {
        return Ok(());
    }

    let unstaged = unstaged_files(root)?;
    let has_partial_stage = staged_rs.iter().any(|p| unstaged.contains(*p));

    if has_partial_stage {
        println!("[hooks] partial stage detected on .rs files; running format check");
        run_inherited(root, "cargo", &["fmt", "--all", "--", "--check"])?;
    } else {
        println!("[hooks] formatting Rust sources");
        run_inherited(root, "cargo", &["fmt", "--all"])?;
        let mut add_args = vec!["add", "--"];
        add_args.extend(staged_rs);
        let _ = run_capture(root, "git", &add_args)?;
    }

    Ok(())
}

/// Runs the `pre-commit` pipeline:
/// 1. `snake_case` path enforcement on added/renamed staged files
/// 2. Content-cached `rustfmt` + `clippy` + fast unit tests when Rust/manifest files change
/// 3. Automatic base-10 version bump (`0.0.1 -> ... -> 0.0.9 -> 0.1.0 -> ... -> 1.0.0`)
///
/// # Errors
///
/// Returns [`RunnerError`] if any validation or command fails.
pub(crate) fn run_pre_commit(cwd: &Path) -> Result<(), RunnerError> {
    let root = repo_root(cwd)?;
    let gdir = git_dir(&root)?;
    let in_merge_or_rebase = is_merge_or_rebase(&gdir);

    let added_or_renamed = staged_files(&root, "AR")?;
    for path in &added_or_renamed {
        naming::validate_path(path)?;
    }

    let all_staged = staged_files(&root, "ACMR")?;
    if all_staged.is_empty() {
        return Ok(());
    }

    let touches_rust = all_staged.iter().any(|p| is_rust_or_manifest(p));
    if touches_rust {
        let fingerprint = quality_fingerprint(&root)?;
        if cache::is_cached(&gdir, QUALITY_CACHE_KEY, &fingerprint) {
            println!("[hooks] quality gate cache hit ({})", &fingerprint[..12]);
        } else {
            maybe_format_and_stage(&root, &all_staged)?;
            println!("[hooks] running clippy (-D warnings)");
            run_inherited(
                &root,
                "cargo",
                &[
                    "clippy",
                    "--workspace",
                    "--all-targets",
                    "--",
                    "-D",
                    "warnings",
                ],
            )?;
            println!("[hooks] running unit tests");
            run_inherited(&root, "cargo", &["test", "--workspace", "--lib", "--bins"])?;
            // Recompute fingerprint after formatting/staging so retries stay cached.
            let post_fp = quality_fingerprint(&root)?;
            cache::store_cache(&gdir, QUALITY_CACHE_KEY, &post_fp)?;
        }
    } else {
        println!("[hooks] no Rust/manifest changes staged; skipping clippy/tests");
    }

    let skip_bump = env::var("TOMATO_SKIP_VERSION_BUMP")
        .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));

    if skip_bump || in_merge_or_rebase {
        println!("[hooks] skipping auto-version bump");
        return Ok(());
    }

    let version_file = root.join("VERSION");
    if !version_file.is_file() {
        return Ok(());
    }

    let head_version = read_git_blob_version(&root, "HEAD:VERSION");
    let current_version = version::read_version_file(&version_file)?;

    match head_version {
        None => {
            println!("[hooks] initial VERSION ({current_version}); skipping bump");
        },
        Some(head_ver) if current_version > head_ver => {
            println!("[hooks] VERSION already bumped ({head_ver} -> {current_version}); keeping");
        },
        Some(_) => {
            let next = current_version.next_commit_version();
            let modified = version::apply_version_update(&root, next, LOCAL_PACKAGES)?;
            let path_strs: Vec<String> = modified
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect();
            let mut add_args = vec!["add", "--"];
            add_args.extend(path_strs.iter().map(String::as_str));
            let _ = run_capture(&root, "git", &add_args)?;
            println!(
                "[hooks] auto-bumped version {current_version} -> {next} ({})",
                path_strs.join(", ")
            );
        },
    }

    Ok(())
}

/// Validates a commit message file during the `commit-msg` hook.
///
/// # Errors
///
/// Returns [`RunnerError`] if the file cannot be read or the format is invalid.
pub(crate) fn run_commit_msg(msg_file: &Path) -> Result<(), RunnerError> {
    let raw = fs::read_to_string(msg_file).map_err(|source| RunnerError::Io {
        path: msg_file.to_path_buf(),
        source,
    })?;
    if let Some(parsed) = commit_msg::validate_commit_message(&raw)? {
        println!(
            "[hooks] commit message ok: {}[{}]: {}",
            parsed.kind, parsed.scope, parsed.summary
        );
    }
    Ok(())
}

/// Manually bumps (or previews with `dry_run`) the repository version across tracked files.
///
/// # Errors
///
/// Returns [`RunnerError`] if version files cannot be read or updated.
pub(crate) fn run_bump(cwd: &Path, dry_run: bool) -> Result<(), RunnerError> {
    let root = repo_root(cwd)?;
    let current = version::read_version_file(&root.join("VERSION"))?;
    let next = current.next_commit_version();

    if dry_run {
        println!("{current} -> {next} (dry-run)");
        return Ok(());
    }

    let modified = version::apply_version_update(&root, next, LOCAL_PACKAGES)?;
    let joined = modified
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(", ");
    println!("bumped {current} -> {next} ({joined})");
    Ok(())
}

/// Prints current version, next version, and cache status.
///
/// # Errors
///
/// Returns [`RunnerError`] if git metadata or `VERSION` cannot be read.
pub(crate) fn run_status(cwd: &Path) -> Result<(), RunnerError> {
    let root = repo_root(cwd)?;
    let gdir = git_dir(&root)?;
    let current = version::read_version_file(&root.join("VERSION"))?;
    let next = current.next_commit_version();
    let fp = quality_fingerprint(&root)?;
    let hit = cache::is_cached(&gdir, QUALITY_CACHE_KEY, &fp);

    println!("current version : {current}");
    println!("next version    : {next}");
    println!(
        "quality cache   : {} ({})",
        if hit { "HIT" } else { "MISS" },
        &fp[..12]
    );
    println!(
        "cache dir       : {}",
        gdir.join(cache::CACHE_DIR_NAME).display()
    );
    Ok(())
}
