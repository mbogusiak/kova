//! Cross-platform, 100% safe-Rust memory probe for verifying Kova's literal
//! 0 MB RAM database driver requirement (`KOVA-110`).
//!
//! Static linking embeds database driver code and read-only/data segments
//! (`rusqlite`/`libsqlite3`, `tokio-postgres`, `mysql_async`) directly inside
//! the main `kova` executable regardless of whether any connection or pool has
//! been created. This module inspects:
//!
//! 1. Process resident memory (RSS / VSZ) via `/proc/<pid>/status` on Linux or
//!    `ps` on macOS.
//! 2. Statically linked database driver symbols in a target binary via `nm`.
//! 3. Dynamically linked or runtime-mapped database driver shared libraries via
//!    `otool -L` / `vmmap` on macOS or `ldd` / `/proc/<pid>/maps` on Linux.
//! 4. Active database driver helper processes (e.g. `kova-db-worker`) and their
//!    individual RSS via `ps`.
//!
//! Every OS output parser is exposed as a pure function so unit and headless
//! integration tests validate both macOS and Linux formats deterministically.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Current JSON schema version emitted by [`DbMemoryProbeReport`].
pub const PROBE_SCHEMA_VERSION: u32 = 1;

/// Default process-name marker used to detect active database driver helper
/// processes (`KOVA-110` / `KOVA-111`).
pub const DEFAULT_HELPER_PROCESS_NAME: &str = "kova-db-worker";

/// Default maximum number of sample symbol names retained per detected driver
/// family in [`StaticDriverSymbolHit`].
pub const DEFAULT_MAX_SYMBOL_SAMPLES: usize = 8;

/// Errors returned by database driver memory probe operations.
#[derive(Debug, Error)]
pub enum ProbeError {
    /// Underlying filesystem or process I/O failed.
    #[error("probe I/O error ({context}): {source}")]
    Io {
        /// Human-readable operation description.
        context: String,
        /// Underlying OS error.
        #[source]
        source: std::io::Error,
    },
    /// An external inspection command (`ps`, `nm`, `otool`, `ldd`, `vmmap`)
    /// exited with a non-zero status.
    #[error("probe command `{command}` failed with status {status:?}: {stderr}")]
    CommandFailed {
        /// Command invocation label.
        command: String,
        /// Process exit code if terminated normally.
        status: Option<i32>,
        /// Captured standard error output.
        stderr: String,
    },
    /// Failed to parse output returned by an OS memory or binary inspection tool.
    #[error("failed to parse {source_kind}: {message}")]
    Parse {
        /// Inspection source identifier (for example `ps`, `/proc/status`).
        source_kind: &'static str,
        /// Parse error details.
        message: String,
    },
    /// JSON serialization failed.
    #[error("failed to serialize probe report: {0}")]
    Serialize(#[from] serde_json::Error),
    /// The current OS is not supported by a live probe operation.
    #[error("live probe operation `{operation}` is not supported on OS `{os}`")]
    UnsupportedPlatform {
        /// Operation name.
        operation: &'static str,
        /// Current `std::env::consts::OS`.
        os: &'static str,
    },
}

/// Lifecycle phase recorded in a [`DbMemoryProbeReport`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbePhase {
    /// Clean IDE startup baseline before any database interaction.
    Baseline,
    /// IDE running with workspace open, strictly before opening the Database panel.
    PreDatabasePanelOpen,
    /// Database panel open with active driver helper process.
    ActiveDatabasePanel,
    /// After closing the Database panel and completing helper hibernation/reap.
    PostHibernate,
}

impl ProbePhase {
    /// Returns the canonical snake-case identifier for this phase.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Baseline => "baseline",
            Self::PreDatabasePanelOpen => "pre_database_panel_open",
            Self::ActiveDatabasePanel => "active_database_panel",
            Self::PostHibernate => "post_hibernate",
        }
    }
}

/// Database driver family detected in binary symbols or loaded shared libraries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DriverFamily {
    /// `SQLite` (`libsqlite3`, `rusqlite`, `libsqlite3-sys`).
    Sqlite,
    /// `PostgreSQL` (`tokio-postgres`, `postgres-protocol`, `libpq`).
    Postgres,
    /// `MySQL` / `MariaDB` (`mysql_async`, `mysql_common`, `libmysqlclient`, `libmariadb`).
    Mysql,
    /// `MongoDB` (`mongodb`, `libmongoc`).
    MongoDb,
    /// `Redis` (`redis`, `hiredis`).
    Redis,
}

impl DriverFamily {
    /// Returns the canonical snake-case identifier for this driver family.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sqlite => "sqlite",
            Self::Postgres => "postgres",
            Self::Mysql => "mysql",
            Self::MongoDb => "mongodb",
            Self::Redis => "redis",
        }
    }
}

/// Resident and virtual memory snapshot for a single OS process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessMemorySnapshot {
    /// Operating system process identifier.
    pub pid: u32,
    /// Resident set size in bytes.
    pub rss_bytes: u64,
    /// Virtual memory size in bytes, if reported by the OS.
    pub vsz_bytes: Option<u64>,
    /// Operating system identifier (`std::env::consts::OS`).
    pub os: String,
    /// CPU architecture identifier (`std::env::consts::ARCH`).
    pub arch: String,
}

/// Summary of statically linked database driver symbols detected in a binary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StaticDriverSymbolHit {
    /// Detected database driver family.
    pub family: DriverFamily,
    /// Total number of matching symbol table entries.
    pub symbol_count: usize,
    /// Up to `max_samples` representative symbol names for auditability.
    pub sample_symbols: Vec<String>,
}

/// A dynamically linked or runtime-mapped shared image belonging to a DB driver.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoadedDriverImage {
    /// Library or memory-mapped file path.
    pub path: String,
    /// Detected database driver family.
    pub family: DriverFamily,
    /// Resident bytes attributed to this image when reported by the OS tool.
    pub resident_bytes: Option<u64>,
}

/// An active database driver helper process observed in the OS process table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelperProcessSample {
    /// Process identifier of the helper.
    pub pid: u32,
    /// Parent process identifier, if available.
    pub ppid: Option<u32>,
    /// Command line string reported by `ps`.
    pub command: String,
    /// Resident set size of the helper process in bytes.
    pub rss_bytes: u64,
}

/// Configuration for executing a live [`run_probe`] pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeConfig {
    /// Lifecycle phase being measured.
    pub phase: ProbePhase,
    /// Optional path to the main IDE binary (e.g. `target/debug/kova`) to check
    /// for statically linked driver symbols and linked shared libraries.
    pub binary_path: Option<PathBuf>,
    /// Optional PID of a running IDE process to measure RSS and mapped images.
    pub pid: Option<u32>,
    /// Substring matched against process command lines to detect helper processes.
    pub helper_process_name: String,
    /// Maximum representative symbols captured per driver family.
    pub max_symbol_samples: usize,
    /// Whether to attempt runtime mapped-image inspection (`vmmap` / `/proc/maps`)
    /// when `pid` is provided.
    pub inspect_process_maps: bool,
}

impl ProbeConfig {
    /// Builds a default configuration for the given lifecycle phase.
    #[must_use]
    pub fn new(phase: ProbePhase) -> Self {
        Self {
            phase,
            binary_path: None,
            pid: None,
            helper_process_name: DEFAULT_HELPER_PROCESS_NAME.to_owned(),
            max_symbol_samples: DEFAULT_MAX_SYMBOL_SAMPLES,
            inspect_process_maps: true,
        }
    }
}

/// Structured, serializable report produced by the KOVA-110 DB driver memory probe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DbMemoryProbeReport {
    /// Report format version ([`PROBE_SCHEMA_VERSION`]).
    pub schema_version: u32,
    /// Lifecycle phase measured.
    pub phase: ProbePhase,
    /// Inspected main binary path, if any.
    pub binary_path: Option<String>,
    /// Inspected main binary file size in bytes, if available.
    pub binary_size_bytes: Option<u64>,
    /// Measured process RSS/VSZ snapshot, if a PID was probed.
    pub process: Option<ProcessMemorySnapshot>,
    /// Statically linked database driver symbols found in the main binary.
    pub static_driver_symbols: Vec<StaticDriverSymbolHit>,
    /// Dynamically linked or runtime-mapped database driver shared images.
    pub loaded_driver_images: Vec<LoadedDriverImage>,
    /// Running database driver helper processes and their RSS.
    pub helper_processes: Vec<HelperProcessSample>,
    /// Non-fatal diagnostic notes (for example fallback notices).
    pub notes: Vec<String>,
}

impl DbMemoryProbeReport {
    /// Returns the total count of statically linked DB driver symbols detected
    /// in the inspected binary.
    #[must_use]
    pub fn total_static_driver_symbols(&self) -> usize {
        self.static_driver_symbols
            .iter()
            .map(|hit| hit.symbol_count)
            .sum()
    }

    /// Returns the sum of reported resident bytes across loaded DB driver
    /// shared images (0 if no images are loaded or none reported resident bytes).
    #[must_use]
    pub fn total_loaded_driver_image_bytes(&self) -> u64 {
        self.loaded_driver_images
            .iter()
            .filter_map(|img| img.resident_bytes)
            .sum()
    }

    /// Returns the sum of RSS in bytes across all active DB driver helper processes.
    #[must_use]
    pub fn total_helper_rss_bytes(&self) -> u64 {
        self.helper_processes.iter().map(|p| p.rss_bytes).sum()
    }

    /// Returns total measured driver-specific resident memory in bytes
    /// (loaded driver images + helper processes).
    ///
    /// Note that statically linked driver symbols still fail
    /// [`Self::passes_zero_ram_gate`] even when their exact page-level RSS
    /// contribution cannot be isolated from the monolithic executable.
    #[must_use]
    pub fn driver_specific_rss_bytes(&self) -> u64 {
        self.total_loaded_driver_image_bytes()
            .saturating_add(self.total_helper_rss_bytes())
    }

    /// Returns `true` if and only if the literal 0 MB pre-open / post-hibernate
    /// DB driver RAM gate passes:
    ///
    /// - zero statically linked DB driver symbols in the main binary,
    /// - zero dynamically linked or mapped DB driver shared libraries, and
    /// - zero running DB driver helper processes.
    #[must_use]
    pub fn passes_zero_ram_gate(&self) -> bool {
        self.static_driver_symbols.is_empty()
            && self.loaded_driver_images.is_empty()
            && self.helper_processes.is_empty()
    }

    /// Returns human-readable reasons explaining every violation of the literal
    /// 0 MB gate. The returned vector is empty iff [`Self::passes_zero_ram_gate`]
    /// is `true`.
    #[must_use]
    pub fn failure_reasons(&self) -> Vec<String> {
        let mut reasons = Vec::new();
        for hit in &self.static_driver_symbols {
            reasons.push(format!(
                "statically linked {} driver symbols present in main binary ({} symbols)",
                hit.family.as_str(),
                hit.symbol_count
            ));
        }
        for img in &self.loaded_driver_images {
            match img.resident_bytes {
                Some(bytes) => reasons.push(format!(
                    "loaded {} driver image `{}` ({bytes} B resident)",
                    img.family.as_str(),
                    img.path
                )),
                None => reasons.push(format!(
                    "loaded {} driver image `{}`",
                    img.family.as_str(),
                    img.path
                )),
            }
        }
        for proc_sample in &self.helper_processes {
            reasons.push(format!(
                "active DB driver helper process pid={} ({} B RSS): {}",
                proc_sample.pid, proc_sample.rss_bytes, proc_sample.command
            ));
        }
        reasons
    }

    /// Serializes this report to pretty-printed JSON.
    ///
    /// # Errors
    ///
    /// Returns [`ProbeError::Serialize`] if JSON serialization fails.
    pub fn to_json_pretty(&self) -> Result<String, ProbeError> {
        Ok(serde_json::to_string_pretty(self)?)
    }
}

/// Classifies a shared-library path or mapped file path into a [`DriverFamily`]
/// if it belongs to a database driver library.
#[must_use]
pub fn classify_driver_image_path(path: &str) -> Option<DriverFamily> {
    let lower = path.to_ascii_lowercase();
    let filename = lower.rsplit('/').next().unwrap_or(lower.as_str());

    if filename.contains("libsqlite3") || filename.contains("sqlite3.") {
        return Some(DriverFamily::Sqlite);
    }
    if filename.contains("libpq.") || filename.starts_with("libpq-") || filename == "libpq" {
        return Some(DriverFamily::Postgres);
    }
    if filename.contains("libmysqlclient")
        || filename.contains("libmariadb")
        || filename.contains("libmysql.")
    {
        return Some(DriverFamily::Mysql);
    }
    if filename.contains("libmongoc") || filename.contains("libbson") {
        return Some(DriverFamily::MongoDb);
    }
    if filename.contains("libhiredis") {
        return Some(DriverFamily::Redis);
    }
    None
}

/// Classifies a single symbol name (from `nm` output, mangled or demangled)
/// into a [`DriverFamily`] if it originates from a database driver crate or
/// native C driver library.
#[must_use]
pub fn classify_driver_symbol(symbol: &str) -> Option<DriverFamily> {
    // Strip leading underscore common on Mach-O symbols (e.g. `_sqlite3_open`).
    let trimmed = symbol.trim_start_matches('_');

    if trimmed.starts_with("sqlite3_")
        || trimmed.contains("libsqlite3_sys")
        || trimmed.contains("rusqlite")
    {
        return Some(DriverFamily::Sqlite);
    }
    if trimmed.contains("tokio_postgres")
        || trimmed.contains("postgres_protocol")
        || trimmed.contains("postgres_types")
        || trimmed.starts_with("PQconnect")
        || trimmed.starts_with("PQexec")
    {
        return Some(DriverFamily::Postgres);
    }
    if trimmed.contains("mysql_async")
        || trimmed.contains("mysql_common")
        || trimmed.starts_with("mysql_real_connect")
        || trimmed.starts_with("mariadb_")
    {
        return Some(DriverFamily::Mysql);
    }
    if trimmed.contains("mongoc_")
        || trimmed.contains("7mongodb")
        || trimmed.contains("mongodb::")
        || trimmed.contains("MongoDbConnection")
    {
        return Some(DriverFamily::MongoDb);
    }
    if trimmed.contains("hiredis")
        || trimmed.contains("redis_async")
        || trimmed.contains("redis::cmd")
        || trimmed.contains("driver5redis")
        || trimmed.contains("RedisConnection")
    {
        return Some(DriverFamily::Redis);
    }
    None
}

/// Parses `ps -o rss=,vsz= -p <pid>` output (values in KiB) into `(rss_bytes, vsz_bytes)`.
///
/// # Errors
///
/// Returns [`ProbeError::Parse`] if the output does not contain two unsigned
/// integers representing KiB values.
pub fn parse_ps_rss_vsz_kib(output: &str) -> Result<(u64, u64), ProbeError> {
    let mut tokens = output.split_whitespace();
    let Some(rss_str) = tokens.next() else {
        return Err(ProbeError::Parse {
            source_kind: "ps",
            message: "empty ps output (process may have exited)".to_owned(),
        });
    };
    let Some(vsz_str) = tokens.next() else {
        return Err(ProbeError::Parse {
            source_kind: "ps",
            message: format!("expected RSS and VSZ columns, got `{output}`"),
        });
    };
    let rss_kib: u64 = rss_str.parse().map_err(|err| ProbeError::Parse {
        source_kind: "ps",
        message: format!("invalid RSS KiB `{rss_str}`: {err}"),
    })?;
    let vsz_kib: u64 = vsz_str.parse().map_err(|err| ProbeError::Parse {
        source_kind: "ps",
        message: format!("invalid VSZ KiB `{vsz_str}`: {err}"),
    })?;
    Ok((rss_kib.saturating_mul(1024), vsz_kib.saturating_mul(1024)))
}

/// Parses Linux `/proc/<pid>/status` content and extracts `(rss_bytes, vsz_bytes)`
/// from `VmRSS:` and optional `VmSize:` lines (values in kB).
///
/// # Errors
///
/// Returns [`ProbeError::Parse`] if `VmRSS:` is missing or malformed.
pub fn parse_proc_status_memory(content: &str) -> Result<(u64, Option<u64>), ProbeError> {
    let mut rss_bytes: Option<u64> = None;
    let mut vsz_bytes: Option<u64> = None;

    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let kib = parse_proc_kb_value(rest, "VmRSS")?;
            rss_bytes = Some(kib.saturating_mul(1024));
        } else if let Some(rest) = line.strip_prefix("VmSize:") {
            let kib = parse_proc_kb_value(rest, "VmSize")?;
            vsz_bytes = Some(kib.saturating_mul(1024));
        }
    }

    let Some(rss) = rss_bytes else {
        return Err(ProbeError::Parse {
            source_kind: "/proc/status",
            message: "missing `VmRSS:` line".to_owned(),
        });
    };
    Ok((rss, vsz_bytes))
}

fn parse_proc_kb_value(rest: &str, field_name: &str) -> Result<u64, ProbeError> {
    let Some(num_str) = rest.split_whitespace().next() else {
        return Err(ProbeError::Parse {
            source_kind: "/proc/status",
            message: format!("missing numeric value for `{field_name}`"),
        });
    };
    num_str.parse::<u64>().map_err(|err| ProbeError::Parse {
        source_kind: "/proc/status",
        message: format!("invalid `{field_name}` value `{num_str}`: {err}"),
    })
}

/// Parses macOS `otool -L <binary>` output and returns any dynamically linked
/// database driver libraries.
#[must_use]
pub fn parse_otool_libraries(output: &str) -> Vec<LoadedDriverImage> {
    let mut seen = BTreeSet::new();
    let mut images = Vec::new();

    for line in output.lines().skip(1) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Format: `/usr/lib/libsqlite3.dylib (compatibility version 9.0.0, current version 351.0.0)`
        let path = trimmed
            .split(" (compatibility version")
            .next()
            .unwrap_or(trimmed)
            .trim();
        if let Some(family) = classify_driver_image_path(path)
            && seen.insert(path.to_owned())
        {
            images.push(LoadedDriverImage {
                path: path.to_owned(),
                family,
                resident_bytes: None,
            });
        }
    }
    images
}

/// Parses Linux `ldd <binary>` output and returns any dynamically linked
/// database driver libraries.
#[must_use]
pub fn parse_ldd_libraries(output: &str) -> Vec<LoadedDriverImage> {
    let mut seen = BTreeSet::new();
    let mut images = Vec::new();

    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Formats:
        //   libsqlite3.so.0 => /usr/lib/x86_64-linux-gnu/libsqlite3.so.0 (0x00007f...)
        //   libpq.so.5 => not found
        //   /lib64/ld-linux-x86-64.so.2 (0x00007f...)
        let candidate = if let Some((lhs, rhs)) = trimmed.split_once("=>") {
            let rhs_clean = rhs.trim();
            if rhs_clean.starts_with("not found") || rhs_clean.is_empty() {
                lhs.trim()
            } else {
                rhs_clean.split_whitespace().next().unwrap_or(lhs.trim())
            }
        } else {
            trimmed.split_whitespace().next().unwrap_or(trimmed)
        };

        if let Some(family) = classify_driver_image_path(candidate)
            && seen.insert(candidate.to_owned())
        {
            images.push(LoadedDriverImage {
                path: candidate.to_owned(),
                family,
                resident_bytes: None,
            });
        }
    }
    images
}

/// Parses Linux `/proc/<pid>/maps` content and returns deduplicated mapped
/// database driver shared libraries.
#[must_use]
pub fn parse_proc_maps_images(content: &str) -> Vec<LoadedDriverImage> {
    let mut seen = BTreeSet::new();
    let mut images = Vec::new();

    for line in content.lines() {
        // `/proc/<pid>/maps` has 5 fixed columns followed by an optional pathname.
        let mut fields = line.splitn(6, char::is_whitespace);
        let _addr = fields.next();
        let _perms = fields.next();
        let _offset = fields.next();
        let _dev = fields.next();
        let _inode = fields.next();
        let Some(rest) = fields.next() else {
            continue;
        };
        let path = rest.trim();
        if path.is_empty() || path.starts_with('[') {
            continue;
        }
        let clean_path = path.strip_suffix(" (deleted)").unwrap_or(path);
        if let Some(family) = classify_driver_image_path(clean_path)
            && seen.insert(clean_path.to_owned())
        {
            images.push(LoadedDriverImage {
                path: clean_path.to_owned(),
                family,
                resident_bytes: None,
            });
        }
    }
    images
}

/// Parses macOS `vmmap <pid>` output and returns mapped database driver images
/// with resident byte counts when present.
#[must_use]
pub fn parse_vmmap_images(output: &str) -> Vec<LoadedDriverImage> {
    let mut by_path: BTreeMap<String, (DriverFamily, Option<u64>)> = BTreeMap::new();

    for line in output.lines() {
        // Look for an absolute path preceded by whitespace (avoids matching
        // permission columns like `r-x/r-x`).
        let Some(slash_idx) = line.find(" /").map(|i| i + 1) else {
            continue;
        };
        let path = line[slash_idx..].trim();
        let Some(family) = classify_driver_image_path(path) else {
            continue;
        };

        let resident = parse_vmmap_bracket_size(line);
        let entry = by_path.entry(path.to_owned()).or_insert((family, None));
        if let Some(bytes) = resident {
            entry.1 = Some(entry.1.unwrap_or(0).saturating_add(bytes));
        }
    }

    by_path
        .into_iter()
        .map(|(path, (family, resident_bytes))| LoadedDriverImage {
            path,
            family,
            resident_bytes,
        })
        .collect()
}

/// Extracts the resident size (2nd column inside `[VSIZE RSDNT DIRTY SWAP]`)
/// from a macOS `vmmap` region line when present.
fn parse_vmmap_bracket_size(line: &str) -> Option<u64> {
    let start = line.find('[')?;
    let end = line[start..].find(']')?;
    let inside = &line[start + 1..start + end];
    let mut cols = inside.split_whitespace();
    let _vsize = cols.next()?;
    let rsdnt = cols.next()?;
    parse_human_size_bytes(rsdnt)
}

fn parse_human_size_bytes(token: &str) -> Option<u64> {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (num_part, multiplier) = if let Some(n) = trimmed.strip_suffix('K') {
        (n, 1024_f64)
    } else if let Some(n) = trimmed.strip_suffix('M') {
        (n, 1024_f64 * 1024_f64)
    } else if let Some(n) = trimmed.strip_suffix('G') {
        (n, 1024_f64 * 1024_f64 * 1024_f64)
    } else if let Some(n) = trimmed.strip_suffix('B') {
        (n, 1_f64)
    } else {
        (trimmed, 1_f64)
    };
    let val: f64 = num_part.parse().ok()?;
    if !val.is_finite() || val < 0.0 {
        return None;
    }
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "validated non-negative finite byte count scaled from vmmap summary"
    )]
    Some((val * multiplier).round() as u64)
}

/// Parses `nm` output (both GNU and Mach-O formats) and groups statically
/// linked database driver symbols by [`DriverFamily`].
#[must_use]
pub fn parse_nm_driver_symbols(
    output: &str,
    max_samples_per_family: usize,
) -> Vec<StaticDriverSymbolHit> {
    let mut counts: BTreeMap<DriverFamily, (usize, Vec<String>)> = BTreeMap::new();

    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Standard `nm` lines:
        //   000000010023a4b0 T _sqlite3_open_v2
        //                    U _sqlite3_close
        //   _sqlite3_prepare_v2 (when invoked with `nm -j`)
        let tokens: Vec<&str> = trimmed.split_whitespace().collect();
        let symbol_name = match tokens.as_slice() {
            [only] => *only,
            [sym_type, name] => {
                // Skip undefined (`U`) external references — those are checked via
                // linked shared images (`otool -L` / `ldd`).
                if *sym_type == "U" {
                    continue;
                }
                *name
            }
            [_addr, sym_type, name, ..] => {
                if *sym_type == "U" {
                    continue;
                }
                *name
            }
            [] => continue,
        };

        if let Some(family) = classify_driver_symbol(symbol_name) {
            let entry = counts.entry(family).or_insert_with(|| (0, Vec::new()));
            entry.0 = entry.0.saturating_add(1);
            if entry.1.len() < max_samples_per_family {
                entry.1.push(symbol_name.to_owned());
            }
        }
    }

    counts
        .into_iter()
        .map(
            |(family, (symbol_count, sample_symbols))| StaticDriverSymbolHit {
                family,
                symbol_count,
                sample_symbols,
            },
        )
        .collect()
}

/// Parses `ps -eo pid=,ppid=,rss=,command=` (or `args=`) output and extracts
/// processes whose command line contains `helper_name_filter` (excluding the
/// probe's own PID if passed in `exclude_pid`).
#[must_use]
pub fn parse_ps_helper_processes(
    output: &str,
    helper_name_filter: &str,
    exclude_pid: Option<u32>,
) -> Vec<HelperProcessSample> {
    if helper_name_filter.is_empty() {
        return Vec::new();
    }
    let mut results = Vec::new();

    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(pid_str) = parts.next() else {
            continue;
        };
        let Some(parent_pid_str) = parts.next() else {
            continue;
        };
        let Some(rss_str) = parts.next() else {
            continue;
        };
        let Ok(pid) = pid_str.parse::<u32>() else {
            continue;
        };
        if exclude_pid == Some(pid) {
            continue;
        }
        let parent_pid = parent_pid_str.parse::<u32>().ok();
        let Ok(rss_kib) = rss_str.parse::<u64>() else {
            continue;
        };
        let command = parts.collect::<Vec<_>>().join(" ");
        if command.contains(helper_name_filter) {
            results.push(HelperProcessSample {
                pid,
                ppid: parent_pid,
                command,
                rss_bytes: rss_kib.saturating_mul(1024),
            });
        }
    }
    results
}

/// Probes RSS and VSZ of a live OS process identified by `pid`.
///
/// # Errors
///
/// Returns [`ProbeError`] if the process cannot be inspected or the platform is
/// unsupported.
pub fn probe_process_memory(pid: u32) -> Result<ProcessMemorySnapshot, ProbeError> {
    let os = std::env::consts::OS;
    let arch = std::env::consts::ARCH;

    if cfg!(target_os = "linux") {
        let status_path = format!("/proc/{pid}/status");
        let content = std::fs::read_to_string(&status_path).map_err(|source| ProbeError::Io {
            context: format!("reading {status_path}"),
            source,
        })?;
        let (rss_bytes, vsz_bytes) = parse_proc_status_memory(&content)?;
        return Ok(ProcessMemorySnapshot {
            pid,
            rss_bytes,
            vsz_bytes,
            os: os.to_owned(),
            arch: arch.to_owned(),
        });
    }

    if cfg!(target_os = "macos") {
        let output = Command::new("ps")
            .args(["-o", "rss=,vsz=", "-p", &pid.to_string()])
            .output()
            .map_err(|source| ProbeError::Io {
                context: format!("spawning ps for pid {pid}"),
                source,
            })?;
        if !output.status.success() {
            return Err(ProbeError::CommandFailed {
                command: format!("ps -o rss=,vsz= -p {pid}"),
                status: output.status.code(),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            });
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let (rss_bytes, vsz_bytes) = parse_ps_rss_vsz_kib(&stdout)?;
        return Ok(ProcessMemorySnapshot {
            pid,
            rss_bytes,
            vsz_bytes: Some(vsz_bytes),
            os: os.to_owned(),
            arch: arch.to_owned(),
        });
    }

    Err(ProbeError::UnsupportedPlatform {
        operation: "probe_process_memory",
        os,
    })
}

/// Inspects a compiled executable for statically linked database driver symbols
/// using `nm`.
///
/// # Errors
///
/// Returns [`ProbeError`] if `nm` fails to execute or returns a non-zero status.
pub fn probe_binary_static_symbols(
    binary_path: &Path,
    max_samples_per_family: usize,
) -> Result<Vec<StaticDriverSymbolHit>, ProbeError> {
    let output = Command::new("nm")
        .arg(binary_path)
        .output()
        .map_err(|source| ProbeError::Io {
            context: format!("spawning nm for {}", binary_path.display()),
            source,
        })?;
    if !output.status.success() {
        return Err(ProbeError::CommandFailed {
            command: format!("nm {}", binary_path.display()),
            status: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        });
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(parse_nm_driver_symbols(&stdout, max_samples_per_family))
}

/// Inspects a compiled executable for dynamically linked database driver
/// libraries (`otool -L` on macOS, `ldd` on Linux).
///
/// # Errors
///
/// Returns [`ProbeError`] if the platform inspection tool fails or the OS is
/// unsupported.
pub fn probe_binary_linked_images(
    binary_path: &Path,
) -> Result<Vec<LoadedDriverImage>, ProbeError> {
    if cfg!(target_os = "macos") {
        let output = Command::new("otool")
            .arg("-L")
            .arg(binary_path)
            .output()
            .map_err(|source| ProbeError::Io {
                context: format!("spawning otool -L for {}", binary_path.display()),
                source,
            })?;
        if !output.status.success() {
            return Err(ProbeError::CommandFailed {
                command: format!("otool -L {}", binary_path.display()),
                status: output.status.code(),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            });
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Ok(parse_otool_libraries(&stdout));
    }

    if cfg!(target_os = "linux") {
        let output = Command::new("ldd")
            .arg(binary_path)
            .output()
            .map_err(|source| ProbeError::Io {
                context: format!("spawning ldd for {}", binary_path.display()),
                source,
            })?;
        if !output.status.success() {
            return Err(ProbeError::CommandFailed {
                command: format!("ldd {}", binary_path.display()),
                status: output.status.code(),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            });
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Ok(parse_ldd_libraries(&stdout));
    }

    Err(ProbeError::UnsupportedPlatform {
        operation: "probe_binary_linked_images",
        os: std::env::consts::OS,
    })
}

/// Inspects runtime-mapped database driver shared libraries for a live process
/// (`/proc/<pid>/maps` on Linux, `vmmap <pid>` on macOS).
///
/// # Errors
///
/// Returns [`ProbeError`] if runtime map inspection fails or the OS is
/// unsupported.
pub fn probe_process_loaded_images(pid: u32) -> Result<Vec<LoadedDriverImage>, ProbeError> {
    if cfg!(target_os = "linux") {
        let maps_path = format!("/proc/{pid}/maps");
        let content = std::fs::read_to_string(&maps_path).map_err(|source| ProbeError::Io {
            context: format!("reading {maps_path}"),
            source,
        })?;
        return Ok(parse_proc_maps_images(&content));
    }

    if cfg!(target_os = "macos") {
        let output = Command::new("vmmap")
            .arg(pid.to_string())
            .output()
            .map_err(|source| ProbeError::Io {
                context: format!("spawning vmmap for pid {pid}"),
                source,
            })?;
        if !output.status.success() {
            return Err(ProbeError::CommandFailed {
                command: format!("vmmap {pid}"),
                status: output.status.code(),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            });
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Ok(parse_vmmap_images(&stdout));
    }

    Err(ProbeError::UnsupportedPlatform {
        operation: "probe_process_loaded_images",
        os: std::env::consts::OS,
    })
}

/// Scans the OS process table for active database driver helper processes
/// matching `helper_name_filter`.
///
/// # Errors
///
/// Returns [`ProbeError`] if `ps` fails to execute.
pub fn probe_helper_processes(
    helper_name_filter: &str,
) -> Result<Vec<HelperProcessSample>, ProbeError> {
    let args = if cfg!(target_os = "linux") {
        ["-eo", "pid=,ppid=,rss=,args="]
    } else {
        ["-eo", "pid=,ppid=,rss=,command="]
    };
    let output = Command::new("ps")
        .args(args)
        .output()
        .map_err(|source| ProbeError::Io {
            context: "spawning ps process list".to_owned(),
            source,
        })?;
    if !output.status.success() {
        return Err(ProbeError::CommandFailed {
            command: format!("ps {}", args.join(" ")),
            status: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        });
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(parse_ps_helper_processes(
        &stdout,
        helper_name_filter,
        Some(std::process::id()),
    ))
}

/// Executes the full DB driver memory probe according to `config`.
///
/// # Errors
///
/// Propagates [`ProbeError`] if a required binary or process measurement fails.
/// Non-fatal runtime map inspection errors (for example `vmmap` permission
/// restrictions under SIP) are recorded in [`DbMemoryProbeReport::notes`].
pub fn run_probe(config: &ProbeConfig) -> Result<DbMemoryProbeReport, ProbeError> {
    let mut notes = Vec::new();
    let mut binary_size_bytes = None;
    let mut static_driver_symbols = Vec::new();
    let mut loaded_driver_images = Vec::new();

    if let Some(binary_path) = &config.binary_path {
        let meta = std::fs::metadata(binary_path).map_err(|source| ProbeError::Io {
            context: format!("stat binary {}", binary_path.display()),
            source,
        })?;
        binary_size_bytes = Some(meta.len());
        static_driver_symbols =
            probe_binary_static_symbols(binary_path, config.max_symbol_samples)?;
        loaded_driver_images = probe_binary_linked_images(binary_path)?;
    }

    let process = if let Some(pid) = config.pid {
        let snap = probe_process_memory(pid)?;
        if config.inspect_process_maps {
            match probe_process_loaded_images(pid) {
                Ok(runtime_images) => {
                    merge_loaded_images(&mut loaded_driver_images, runtime_images);
                }
                Err(err) => notes.push(format!(
                    "runtime mapped-image inspection skipped for pid {pid}: {err}"
                )),
            }
        }
        Some(snap)
    } else {
        None
    };

    let helper_processes = probe_helper_processes(&config.helper_process_name)?;

    Ok(DbMemoryProbeReport {
        schema_version: PROBE_SCHEMA_VERSION,
        phase: config.phase,
        binary_path: config.binary_path.as_ref().map(|p| p.display().to_string()),
        binary_size_bytes,
        process,
        static_driver_symbols,
        loaded_driver_images,
        helper_processes,
        notes,
    })
}

fn merge_loaded_images(existing: &mut Vec<LoadedDriverImage>, incoming: Vec<LoadedDriverImage>) {
    for img in incoming {
        if let Some(slot) = existing.iter_mut().find(|e| e.path == img.path) {
            if slot.resident_bytes.is_none() {
                slot.resident_bytes = img.resident_bytes;
            }
        } else {
            existing.push(img);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_macos_ps_rss_and_vsz() {
        let parsed = parse_ps_rss_vsz_kib("  102400  419430400 \n");
        assert!(parsed.is_ok());
        if let Ok((rss, vsz)) = parsed {
            assert_eq!(rss, 102_400 * 1024);
            assert_eq!(vsz, 419_430_400 * 1024);
        }

        assert!(parse_ps_rss_vsz_kib("").is_err());
        assert!(parse_ps_rss_vsz_kib("1234").is_err());
        assert!(parse_ps_rss_vsz_kib("abc 1234").is_err());
    }

    #[test]
    fn parses_linux_proc_status_memory() {
        let fixture = "\
Name:\tkova
State:\tS (sleeping)
VmSize:\t 1234560 kB
VmRSS:\t  148000 kB
Threads:\t12
";
        let parsed = parse_proc_status_memory(fixture);
        assert!(parsed.is_ok());
        if let Ok((rss, vsz)) = parsed {
            assert_eq!(rss, 148_000 * 1024);
            assert_eq!(vsz, Some(1_234_560 * 1024));
        }

        assert!(parse_proc_status_memory("Name:\tkova\n").is_err());
    }

    #[test]
    fn parses_macos_otool_and_vmmap_driver_images() {
        let otool_fixture = "\
target/debug/kova:
\t/System/Library/Frameworks/CoreFoundation.framework/Versions/A/CoreFoundation (compatibility version 150.0.0, current version 2420.0.0)
\t/usr/lib/libsqlite3.dylib (compatibility version 9.0.0, current version 351.0.0)
\t/opt/homebrew/opt/libpq/lib/libpq.5.dylib (compatibility version 5.0.0, current version 5.16.0)
\t/usr/lib/libSystem.B.dylib (compatibility version 1.0.0, current version 1345.0.0)
";
        let otool_images = parse_otool_libraries(otool_fixture);
        assert_eq!(otool_images.len(), 2);
        assert_eq!(otool_images[0].family, DriverFamily::Sqlite);
        assert_eq!(otool_images[0].path, "/usr/lib/libsqlite3.dylib");
        assert_eq!(otool_images[1].family, DriverFamily::Postgres);

        let vmmap_fixture = "\
__TEXT  0000000180000000-0000000180200000 [ 2048K  1024K     0K     0K] r-x/r-x SM=COW  /usr/lib/libsqlite3.dylib
__DATA  0000000180200000-0000000180210000 [   64K    32K    16K     0K] rw-/rw- SM=COW  /usr/lib/libsqlite3.dylib
__TEXT  0000000190000000-0000000190400000 [ 4096K  2048K     0K     0K] r-x/r-x SM=COW  /usr/lib/libSystem.B.dylib
";
        let vmmap_images = parse_vmmap_images(vmmap_fixture);
        assert_eq!(vmmap_images.len(), 1);
        assert_eq!(vmmap_images[0].family, DriverFamily::Sqlite);
        assert_eq!(vmmap_images[0].resident_bytes, Some((1024 + 32) * 1024));
    }

    #[test]
    fn parses_linux_ldd_and_proc_maps_driver_images() {
        let ldd_fixture = "\
\tlinux-vdso.so.1 (0x00007ffc12340000)
\tlibsqlite3.so.0 => /usr/lib/x86_64-linux-gnu/libsqlite3.so.0 (0x00007f0000100000)
\tlibmariadb.so.3 => /usr/lib/x86_64-linux-gnu/libmariadb.so.3 (0x00007f0000300000)
\tlibc.so.6 => /lib/x86_64-linux-gnu/libc.so.6 (0x00007f0000500000)
";
        let ldd_images = parse_ldd_libraries(ldd_fixture);
        assert_eq!(ldd_images.len(), 2);
        assert_eq!(ldd_images[0].family, DriverFamily::Sqlite);
        assert_eq!(ldd_images[1].family, DriverFamily::Mysql);

        let maps_fixture = "\
7f0000100000-7f0000150000 r-xp 00000000 08:01 12345 /usr/lib/x86_64-linux-gnu/libpq.so.5.16
7f0000150000-7f0000160000 rw-p 00050000 08:01 12345 /usr/lib/x86_64-linux-gnu/libpq.so.5.16
7f0000200000-7f0000210000 rw-p 00000000 00:00 0 [heap]
";
        let maps_images = parse_proc_maps_images(maps_fixture);
        assert_eq!(maps_images.len(), 1);
        assert_eq!(maps_images[0].family, DriverFamily::Postgres);
        assert_eq!(
            maps_images[0].path,
            "/usr/lib/x86_64-linux-gnu/libpq.so.5.16"
        );
    }

    #[test]
    fn parses_nm_static_driver_symbols_and_ignores_undefined_refs() {
        let nm_fixture = "\
0000000100001000 T _sqlite3_open_v2
0000000100001100 T _sqlite3_close
0000000100001200 T __ZN14tokio_postgres6client6Client5query17h1234567890abcdefE
0000000100001300 T __ZN11mysql_async4conn4Conn3new17h1234567890abcdefE
                 U _sqlite3_prepare_v2
0000000100001400 T _kova_main_entry
";
        let hits = parse_nm_driver_symbols(nm_fixture, 1);
        assert_eq!(hits.len(), 3);
        assert_eq!(hits[0].family, DriverFamily::Sqlite);
        assert_eq!(hits[0].symbol_count, 2);
        assert_eq!(hits[0].sample_symbols.len(), 1);
        assert_eq!(hits[1].family, DriverFamily::Postgres);
        assert_eq!(hits[1].symbol_count, 1);
        assert_eq!(hits[2].family, DriverFamily::Mysql);
        assert_eq!(hits[2].symbol_count, 1);
    }

    #[test]
    fn parses_helper_processes_from_ps_table() {
        let ps_fixture = "\
  100     1  98000 /Applications/Kova.app/Contents/MacOS/kova
  201   100  18432 /Applications/Kova.app/Contents/MacOS/kova-db-worker --socket /tmp/kova.sock
  202   100   4096 /bin/zsh
";
        let helpers = parse_ps_helper_processes(ps_fixture, DEFAULT_HELPER_PROCESS_NAME, Some(999));
        assert_eq!(helpers.len(), 1);
        assert_eq!(helpers[0].pid, 201);
        assert_eq!(helpers[0].ppid, Some(100));
        assert_eq!(helpers[0].rss_bytes, 18_432 * 1024);

        let excluded =
            parse_ps_helper_processes(ps_fixture, DEFAULT_HELPER_PROCESS_NAME, Some(201));
        assert_eq!(excluded, Vec::new());
    }

    #[test]
    fn zero_ram_gate_enforces_literal_zero_across_all_surfaces() {
        let clean = DbMemoryProbeReport {
            schema_version: PROBE_SCHEMA_VERSION,
            phase: ProbePhase::PreDatabasePanelOpen,
            binary_path: Some("/usr/local/bin/kova".to_owned()),
            binary_size_bytes: Some(50_000_000),
            process: Some(ProcessMemorySnapshot {
                pid: 42,
                rss_bytes: 95_000_000,
                vsz_bytes: Some(400_000_000),
                os: "macos".to_owned(),
                arch: "aarch64".to_owned(),
            }),
            static_driver_symbols: Vec::new(),
            loaded_driver_images: Vec::new(),
            helper_processes: Vec::new(),
            notes: Vec::new(),
        };
        assert!(clean.passes_zero_ram_gate());
        assert_eq!(clean.failure_reasons(), Vec::<String>::new());
        assert_eq!(clean.driver_specific_rss_bytes(), 0);
        assert!(clean.to_json_pretty().is_ok());

        let mut static_violation = clean.clone();
        static_violation
            .static_driver_symbols
            .push(StaticDriverSymbolHit {
                family: DriverFamily::Sqlite,
                symbol_count: 1420,
                sample_symbols: vec!["_sqlite3_open_v2".to_owned()],
            });
        assert!(!static_violation.passes_zero_ram_gate());
        assert_eq!(static_violation.total_static_driver_symbols(), 1420);
        assert_eq!(static_violation.failure_reasons().len(), 1);

        let mut helper_violation = clean;
        helper_violation.helper_processes.push(HelperProcessSample {
            pid: 99,
            ppid: Some(42),
            command: "kova-db-worker".to_owned(),
            rss_bytes: 16 * 1024 * 1024,
        });
        assert!(!helper_violation.passes_zero_ram_gate());
        assert_eq!(
            helper_violation.driver_specific_rss_bytes(),
            16 * 1024 * 1024
        );
        assert_eq!(helper_violation.failure_reasons().len(), 1);
    }

    #[test]
    fn live_probe_measures_current_process() {
        let mut config = ProbeConfig::new(ProbePhase::Baseline);
        config.pid = Some(std::process::id());
        config.inspect_process_maps = false;

        let report = run_probe(&config);
        assert!(report.is_ok(), "live probe failed: {report:?}");
        if let Ok(rep) = report {
            assert_eq!(rep.schema_version, PROBE_SCHEMA_VERSION);
            assert_eq!(rep.phase, ProbePhase::Baseline);
            assert!(rep.process.is_some());
            if let Some(proc_snap) = &rep.process {
                assert_eq!(proc_snap.pid, std::process::id());
                assert!(proc_snap.rss_bytes > 0);
            }
        }
    }
}
