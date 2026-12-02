//! Offline compaction for mappy append-only files.
//!
//! The compactor is deliberately single-purpose: it rewrites an AOF with one
//! final `Set` per live key, keeps a hard-link backup, and refuses to run while
//! another process still holds the AOF open.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use mappy_core::{AofCompactionReport, CompactOptions, analyze_aof, compact_aof};

/// How the compactor treats an existing hard-link backup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupMode {
    /// Keep a hard-link backup, replacing an existing one.
    Link,
    /// Do not create a backup; use this only when one already exists.
    Skip,
    /// Replace an existing hard-link backup.
    Overwrite,
}

/// Whether the run compacts the AOF or only analyzes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunMode {
    /// Rewrite the AOF.
    Compact,
    /// Analyze without touching the AOF.
    Analyze,
}

/// Options for one compaction run.
#[derive(Debug, Clone)]
pub struct RunOptions {
    /// Path to the AOF to compact.
    pub aof: PathBuf,
    /// Backup policy for the original AOF.
    pub backup: BackupMode,
    /// Maximum number of open descriptors to report when refusing a run.
    pub max_open_holders: usize,
    /// Explicit confirmation that the owning service is stopped.
    pub confirm_offline: bool,
    /// Compact or analyze only.
    pub mode: RunMode,
}

impl RunOptions {
    /// Build options for an AOF path with conservative defaults.
    pub fn new(aof: impl Into<PathBuf>) -> Self {
        Self {
            aof: aof.into(),
            backup: BackupMode::Link,
            max_open_holders: 5,
            confirm_offline: false,
            mode: RunMode::Compact,
        }
    }
}

/// Run one compaction and return its metrics.
///
/// # Errors
///
/// Returns an error when the AOF cannot be resolved, when offline confirmation
/// is missing, when another process still holds the AOF open, or when the
/// underlying analyze/compact call fails.
pub fn run(options: &RunOptions) -> Result<AofCompactionReport> {
    let aof = canonical_existing(&options.aof)?;
    if options.mode == RunMode::Analyze {
        return analyze_aof(&aof).with_context(|| format!("failed to analyze {}", aof.display()));
    }
    if !options.confirm_offline {
        bail!("refusing to compact without --offline; stop the owning service first");
    }
    let holders = open_holders(&aof)?;
    if !holders.is_empty() {
        let shown = holders
            .iter()
            .take(options.max_open_holders)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        bail!(
            "refusing to compact while {} process(es) hold {}: {}",
            holders.len(),
            aof.display(),
            shown
        );
    }

    let compact_options = CompactOptions {
        backup_path: None,
        overwrite_backup: options.backup == BackupMode::Overwrite,
        skip_backup: options.backup == BackupMode::Skip,
    };
    compact_aof(&aof, compact_options)
        .with_context(|| format!("failed to compact {}", aof.display()))
}

fn canonical_existing(path: &Path) -> Result<PathBuf> {
    let canonical = std::fs::canonicalize(path)
        .with_context(|| format!("cannot resolve {}", path.display()))?;
    if !canonical.is_file() {
        bail!("{} is not a file", canonical.display());
    }
    Ok(canonical)
}

fn open_holders(aof: &Path) -> Result<Vec<String>> {
    let proc = Path::new("/proc");
    if !proc.is_dir() {
        return Ok(Vec::new());
    }
    let mut holders = Vec::new();
    let entries = std::fs::read_dir(proc).context("cannot enumerate /proc")?;
    for entry in entries {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let fd_dir = entry.path().join("fd");
        let Ok(fds) = std::fs::read_dir(fd_dir) else {
            continue;
        };
        for fd in fds.flatten() {
            let Ok(target) = std::fs::read_link(fd.path()) else {
                continue;
            };
            if let Ok(canonical) = std::fs::canonicalize(&target)
                && canonical == aof
            {
                holders.push(format!("pid {name}"));
                break;
            }
        }
    }
    holders.sort();
    holders.dedup();
    Ok(holders)
}
