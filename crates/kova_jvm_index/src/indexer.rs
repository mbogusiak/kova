//! Parallel `rayon`-backed workspace indexer for JVM sources and `.jar`/`.jmod` archives.

use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rayon::prelude::*;

use crate::bytecode::{BytecodeScanOptions, scan_jar_archive};
use crate::classpath::ClasspathEntry;
use crate::discovery::{SourceDiscoveryOptions, collect_project_sources};
use crate::error::JvmIndexError;
use crate::model::{JvmSourceOrigin, ParsedClassUnit};
use crate::source::{SourceScanOptions, parse_source_file};

/// Configuration for [`WorkspaceIndexer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexerConfig {
    /// Number of worker threads in the dedicated `rayon` pool.
    pub worker_threads: usize,
    /// Options for `.jar`/`.jmod` bytecode scanning.
    pub bytecode: BytecodeScanOptions,
    /// Options for `.java`/`.kt`/`.kts` source scanning.
    pub source: SourceScanOptions,
    /// Options for `.gitignore`-aware source file discovery.
    pub discovery: SourceDiscoveryOptions,
}

impl Default for IndexerConfig {
    fn default() -> Self {
        let cores = std::thread::available_parallelism().map_or(2, NonZeroUsize::get);
        Self {
            worker_threads: (cores / 2).clamp(1, 6),
            bytecode: BytecodeScanOptions::default(),
            source: SourceScanOptions::default(),
            discovery: SourceDiscoveryOptions::default(),
        }
    }
}

/// Cooperative cancellation token checked before each file or archive task.
#[derive(Debug, Clone, Default)]
pub struct IndexCancelToken {
    cancelled: Arc<AtomicBool>,
}

impl IndexCancelToken {
    /// Creates a new uncancelled token.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Signals cancellation to any active indexing run sharing this token.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    /// Returns `true` if [`Self::cancel`] has been called.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

/// Summary statistics for a completed [`JvmWorkspaceIndex`] build.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct IndexStats {
    /// Number of project source files parsed.
    pub source_files_scanned: usize,
    /// Number of `.jar`/`.jmod` archives scanned.
    pub archives_scanned: usize,
    /// Total number of deduplicated types in the index.
    pub total_types: usize,
}

/// Aggregated, deterministically ordered JVM symbol index for a workspace.
///
/// Maintains project source units separately from classpath units so that
/// [`Self::reindex_source_file`] and [`Self::remove_source_file`] can update
/// project types in $O(\text{symbols in file})$ while preserving `ProjectSource > JarEntry`
/// precedence.
#[derive(Debug, Clone, Default)]
pub struct JvmWorkspaceIndex {
    source_units_by_file: HashMap<PathBuf, Vec<ParsedClassUnit>>,
    shadowed_classpath: HashMap<String, ParsedClassUnit>,
    merged_units: Vec<ParsedClassUnit>,
    stats: IndexStats,
}

impl JvmWorkspaceIndex {
    pub(crate) fn from_parts(
        source_units_by_file: HashMap<PathBuf, Vec<ParsedClassUnit>>,
        classpath_units: Vec<ParsedClassUnit>,
        source_files_scanned: usize,
        archives_scanned: usize,
    ) -> Self {
        let mut by_fqcn: HashMap<String, ParsedClassUnit> =
            HashMap::with_capacity(classpath_units.len());
        for unit in classpath_units {
            by_fqcn.entry(unit.ty.fqcn.clone()).or_insert(unit);
        }

        let mut index = Self {
            source_units_by_file,
            shadowed_classpath: HashMap::new(),
            merged_units: Vec::new(),
            stats: IndexStats {
                source_files_scanned,
                archives_scanned,
                total_types: 0,
            },
        };
        index.merge_with_sources(by_fqcn);
        index
    }

    fn rebuild_merged(&mut self) {
        let mut by_fqcn: HashMap<String, ParsedClassUnit> =
            HashMap::with_capacity(self.merged_units.len() + self.shadowed_classpath.len());

        for unit in std::mem::take(&mut self.merged_units) {
            if !matches!(unit.ty.origin, JvmSourceOrigin::ProjectSource { .. }) {
                by_fqcn.entry(unit.ty.fqcn.clone()).or_insert(unit);
            }
        }
        for (fqcn, unit) in self.shadowed_classpath.drain() {
            by_fqcn.entry(fqcn).or_insert(unit);
        }

        self.merge_with_sources(by_fqcn);
    }

    fn merge_with_sources(&mut self, mut by_fqcn: HashMap<String, ParsedClassUnit>) {
        self.shadowed_classpath.clear();

        // ProjectSource always takes precedence over JarEntry/ClassFile; preserve any
        // overwritten classpath unit so incremental edits/deletes can restore it.
        for units in self.source_units_by_file.values() {
            for unit in units {
                if let Some(prev) = by_fqcn.insert(unit.ty.fqcn.clone(), unit.clone())
                    && !matches!(prev.ty.origin, JvmSourceOrigin::ProjectSource { .. })
                {
                    self.shadowed_classpath.insert(prev.ty.fqcn.clone(), prev);
                }
            }
        }

        let mut merged: Vec<ParsedClassUnit> = by_fqcn.into_values().collect();
        merged.sort_by(|a, b| {
            a.ty.fqcn
                .cmp(&b.ty.fqcn)
                .then_with(|| origin_rank(&a.ty.origin).cmp(&origin_rank(&b.ty.origin)))
        });

        self.stats.total_types = merged.len();
        self.merged_units = merged;
    }

    /// Returns all indexed types in deterministic FQCN order.
    #[must_use]
    pub fn types(&self) -> &[ParsedClassUnit] {
        &self.merged_units
    }

    /// Returns summary statistics for this index.
    #[must_use]
    pub const fn stats(&self) -> &IndexStats {
        &self.stats
    }

    /// Looks up an indexed type by its fully qualified class name.
    #[must_use]
    pub fn find_by_fqcn(&self, fqcn: &str) -> Option<&ParsedClassUnit> {
        self.merged_units
            .binary_search_by(|u| u.ty.fqcn.as_str().cmp(fqcn))
            .ok()
            .and_then(|idx| self.merged_units.get(idx))
    }

    /// Incrementally re-parses a single project source file and updates the index.
    ///
    /// # Errors
    ///
    /// Returns [`JvmIndexError`] if parsing fails.
    pub fn reindex_source_file(
        &mut self,
        rel_path: &Path,
        source: &str,
        options: &SourceScanOptions,
    ) -> Result<(), JvmIndexError> {
        let units = parse_source_file(rel_path, source, options)?;
        if units.is_empty() {
            self.source_units_by_file.remove(rel_path);
        } else {
            self.source_units_by_file
                .insert(rel_path.to_path_buf(), units);
        }
        self.stats.source_files_scanned = self.source_units_by_file.len();
        self.rebuild_merged();
        Ok(())
    }

    /// Removes all symbols originating from `rel_path`, restoring any shadowed classpath types.
    pub fn remove_source_file(&mut self, rel_path: &Path) {
        self.source_units_by_file.remove(rel_path);
        self.stats.source_files_scanned = self.source_units_by_file.len();
        self.rebuild_merged();
    }
}

const fn origin_rank(origin: &JvmSourceOrigin) -> u8 {
    match origin {
        JvmSourceOrigin::ProjectSource { .. } => 0,
        JvmSourceOrigin::ClassFile { .. } => 1,
        JvmSourceOrigin::JarEntry { .. } | JvmSourceOrigin::JmodEntry { .. } => 2,
    }
}

/// Multi-threaded workspace indexer running on a bounded `rayon::ThreadPool`.
#[derive(Debug)]
pub struct WorkspaceIndexer {
    config: IndexerConfig,
    pool: rayon::ThreadPool,
}

impl WorkspaceIndexer {
    /// Returns the indexer configuration.
    #[must_use]
    pub const fn config(&self) -> &IndexerConfig {
        &self.config
    }
    /// Creates a new [`WorkspaceIndexer`] with a dedicated `rayon` thread pool.
    ///
    /// # Errors
    ///
    /// Returns [`JvmIndexError::Io`] if the `rayon` thread pool cannot be constructed.
    pub fn new(config: IndexerConfig) -> Result<Self, JvmIndexError> {
        let threads = config.worker_threads.max(1);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|i| format!("kova-jvm-index-{i}"))
            .build()
            .map_err(|err| JvmIndexError::Io {
                path: String::from("<rayon-thread-pool>"),
                message: err.to_string(),
            })?;
        Ok(Self { config, pool })
    }

    /// Indexes all project sources under `project_root` and all `classpath` archives in parallel.
    ///
    /// # Errors
    ///
    /// Returns [`JvmIndexError::Cancelled`] if `cancel` is triggered, or [`JvmIndexError`]
    /// on fatal discovery/archive errors.
    pub fn index_project(
        &self,
        project_root: &Path,
        classpath: &[ClasspathEntry],
        cancel: &IndexCancelToken,
    ) -> Result<JvmWorkspaceIndex, JvmIndexError> {
        if cancel.is_cancelled() {
            return Err(JvmIndexError::Cancelled);
        }

        let sources = collect_project_sources(project_root, &self.config.discovery)?;
        let source_opts = self.config.source;
        let bytecode_opts = &self.config.bytecode;

        let (source_res, archive_res) = self.pool.install(|| {
            rayon::join(
                || {
                    sources
                        .par_iter()
                        .map(
                            |file| -> Result<(PathBuf, Vec<ParsedClassUnit>), JvmIndexError> {
                                if cancel.is_cancelled() {
                                    return Err(JvmIndexError::Cancelled);
                                }
                                let content =
                                    std::fs::read_to_string(&file.abs_path).map_err(|err| {
                                        JvmIndexError::Io {
                                            path: file.abs_path.display().to_string(),
                                            message: err.to_string(),
                                        }
                                    })?;
                                let units =
                                    parse_source_file(&file.rel_path, &content, &source_opts)?;
                                Ok((file.rel_path.clone(), units))
                            },
                        )
                        .collect::<Result<Vec<_>, _>>()
                },
                || {
                    classpath
                        .par_iter()
                        .map(|entry| -> Result<Vec<ParsedClassUnit>, JvmIndexError> {
                            if cancel.is_cancelled() {
                                return Err(JvmIndexError::Cancelled);
                            }
                            let scanned = scan_jar_archive(&entry.path, bytecode_opts)?;
                            Ok(scanned.units)
                        })
                        .collect::<Result<Vec<_>, _>>()
                },
            )
        });

        let source_pairs = source_res?;
        let archive_batches = archive_res?;

        let source_files_scanned = source_pairs.len();
        let archives_scanned = archive_batches.len();

        let mut source_units_by_file = HashMap::with_capacity(source_files_scanned);
        for (rel_path, units) in source_pairs {
            if !units.is_empty() {
                source_units_by_file.insert(rel_path, units);
            }
        }

        let classpath_units: Vec<ParsedClassUnit> = archive_batches.into_iter().flatten().collect();

        Ok(JvmWorkspaceIndex::from_parts(
            source_units_by_file,
            classpath_units,
            source_files_scanned,
            archives_scanned,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{JvmModifiers, JvmSymbolKind, JvmTypeEntry, split_package_and_simple};

    fn make_unit(fqcn: &str, origin: JvmSourceOrigin) -> ParsedClassUnit {
        let (package_name, simple_name) = split_package_and_simple(fqcn);
        ParsedClassUnit {
            ty: JvmTypeEntry {
                fqcn: fqcn.to_owned(),
                binary_name: fqcn.to_owned(),
                simple_name,
                package_name,
                kind: JvmSymbolKind::Class,
                modifiers: JvmModifiers::default(),
                super_fqcn: None,
                interfaces: Vec::new(),
                origin,
            },
            members: Vec::new(),
        }
    }

    fn jar_origin(entry: &str) -> JvmSourceOrigin {
        JvmSourceOrigin::JarEntry {
            jar_path: PathBuf::from("libs/dep.jar"),
            entry_name: entry.to_owned(),
        }
    }

    fn src_origin(rel: &str) -> JvmSourceOrigin {
        JvmSourceOrigin::ProjectSource {
            rel_path: PathBuf::from(rel),
            line: 0,
            column: 0,
        }
    }

    #[test]
    fn binary_search_lookup_and_shadow_restoration() {
        let mut sources = HashMap::new();
        sources.insert(
            PathBuf::from("src/a/Alpha.java"),
            vec![make_unit("a.Alpha", src_origin("src/a/Alpha.java"))],
        );
        sources.insert(
            PathBuf::from("src/a/Dup.java"),
            vec![make_unit("a.Alpha", src_origin("src/a/Dup.java"))],
        );

        let classpath = vec![
            make_unit("a.Alpha", jar_origin("a/Alpha.class")),
            make_unit("b.Beta", jar_origin("b/Beta.class")),
            make_unit("a.Alpha", jar_origin("a/AlphaDuplicate.class")),
        ];

        let mut index = JvmWorkspaceIndex::from_parts(sources, classpath, 2, 1);
        assert_eq!(index.stats().total_types, 2);
        assert!(index.find_by_fqcn("0.Before").is_none());
        assert!(index.find_by_fqcn("z.After").is_none());
        assert!(index.find_by_fqcn("b.Beta").is_some());

        let Some(alpha) = index.find_by_fqcn("a.Alpha") else {
            panic!("a.Alpha must exist");
        };
        assert!(matches!(
            alpha.ty.origin,
            JvmSourceOrigin::ProjectSource { .. }
        ));

        // Removing one colliding source keeps the remaining ProjectSource and shadowed JAR.
        index.remove_source_file(Path::new("src/a/Dup.java"));
        let Some(still_src) = index.find_by_fqcn("a.Alpha") else {
            panic!("a.Alpha must remain");
        };
        assert!(matches!(
            still_src.ty.origin,
            JvmSourceOrigin::ProjectSource { .. }
        ));

        // Reindexing the remaining file to another class restores the shadowed JAR class.
        assert!(
            index
                .reindex_source_file(
                    Path::new("src/a/Alpha.java"),
                    "package a;\npublic class Gamma {}\n",
                    &SourceScanOptions::default(),
                )
                .is_ok()
        );
        assert!(index.find_by_fqcn("a.Gamma").is_some());
        let Some(restored) = index.find_by_fqcn("a.Alpha") else {
            panic!("a.Alpha JAR entry must be restored");
        };
        assert!(matches!(
            restored.ty.origin,
            JvmSourceOrigin::JarEntry { .. }
        ));

        // Re-shadowing a.Alpha and then removing the file restores a.Alpha again.
        assert!(
            index
                .reindex_source_file(
                    Path::new("src/a/Alpha.java"),
                    "package a;\npublic class Alpha {}\n",
                    &SourceScanOptions::default(),
                )
                .is_ok()
        );
        assert!(index.find_by_fqcn("a.Gamma").is_none());
        index.remove_source_file(Path::new("src/a/Alpha.java"));
        let Some(restored_again) = index.find_by_fqcn("a.Alpha") else {
            panic!("a.Alpha JAR entry must be restored after remove");
        };
        assert!(matches!(
            restored_again.ty.origin,
            JvmSourceOrigin::JarEntry { .. }
        ));
    }
}
