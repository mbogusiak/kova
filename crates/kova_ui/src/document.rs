//! Open-document state machine (`DocumentState`) and save requests (`KOVA-016`).
//!
//! Pure Rust with no GPUI or `tokio` types: `kova_ui` never touches the disk. Save
//! requests are handed to a [`SaveSink`] supplied by `kova_app`, which performs the
//! atomic write on its `tokio` runtime and reports back via
//! [`DocumentState::finish_save`].

use std::fmt;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use kova_buffer::BufferSnapshot;
use kova_core::WorktreeId;
use kova_core::completion::{CompletionProposal, CompletionTextEdit, CompletionTriggerKind};
use kova_core::hover::{HoverDocTrigger, HoverQuickDoc};
use kova_core::parameter_info::ParameterInfoSignature;
use kova_core::quick_fix::QuickFixItem;

/// Identifies a document scoped to an active physical worktree (`KOVA-098`).
///
/// The same relative path (e.g. `src/lib.rs`) opened in two different worktrees produces two
/// distinct keys so buffers, dirty state, and editor tabs never collide across worktrees.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WorktreeDocumentKey {
    /// Active worktree identifier, or `None` when no worktree context is bound.
    pub worktree_id: Option<WorktreeId>,
    /// Path relative to the worktree root (or an absolute / virtual `kova-*://` path).
    pub rel_path: PathBuf,
}

impl WorktreeDocumentKey {
    /// Creates a new worktree-scoped document key.
    #[must_use]
    pub fn new(worktree_id: Option<WorktreeId>, rel_path: impl Into<PathBuf>) -> Self {
        Self {
            worktree_id,
            rel_path: rel_path.into(),
        }
    }
}

/// Status-bar message when saving an *Untitled* buffer without a path.
pub const SAVE_PATH_REQUIRED_MESSAGE: &str = "Save path required (open via `kova <path>`)";

/// Request to atomically persist `snapshot` at `path`, issued on `Cmd+S` / `Ctrl+S`.
#[derive(Debug, Clone)]
pub struct SaveRequest {
    /// Target file path.
    pub path: PathBuf,
    /// $O(1)$ immutable snapshot of the buffer to write.
    pub snapshot: BufferSnapshot,
    /// Ticket identifying this save when the result comes back.
    pub ticket: SaveTicket,
    /// Open workspace root directory, if any (used by Format on Save tool discovery).
    pub project_root: Option<PathBuf>,
    /// Whether `editor.format_on_save` is enabled for this save (`KOVA-129`).
    pub format_on_save: bool,
}

/// Source of process-wide unique document generations, so a [`SaveTicket`] identifies the
/// document that issued it even when several documents are open in tabs and splits.
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

fn next_generation() -> u64 {
    NEXT_GENERATION.fetch_add(1, Ordering::Relaxed)
}

/// Identifies one in-flight save (document generation + buffer revision).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SaveTicket {
    /// Document generation; unique per process and renewed whenever a different buffer is
    /// loaded into the document.
    pub generation: u64,
    /// Buffer revision (`BufferSnapshot::version`) being written.
    pub revision: u64,
}

/// Callback that performs a [`SaveRequest`] off the UI thread.
pub type SaveSink = Arc<dyn Fn(SaveRequest) + Send + Sync>;

/// Request to resolve the definition of the symbol at `cursor_byte` in `source_path`
/// (`KOVA-051`), dispatched to a host [`DefinitionSink`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefinitionRequest {
    /// Monotonic request identifier so stale async replies can be discarded.
    pub request_id: u64,
    /// Open workspace root directory, if any.
    pub project_root: Option<PathBuf>,
    /// Active document key (project-relative inside workspace, or absolute outside).
    pub source_path: PathBuf,
    /// Full text snapshot of the active document.
    pub source_text: String,
    /// Byte offset of the identifier under the caret or click.
    pub cursor_byte: usize,
    /// 1-based line number of the request origin.
    pub line: usize,
    /// 1-based character column of the request origin.
    pub column: usize,
    /// In-memory contents of currently open buffers.
    pub open_buffers: Vec<(PathBuf, String)>,
    /// Project-relative paths from the workspace tree.
    pub workspace_files: Vec<PathBuf>,
}

/// Target document produced by a *Go to Definition* resolution (`KOVA-051`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DefinitionTargetKind {
    /// A source file belonging to the open workspace.
    WorkspaceFile {
        /// Project-relative path (or matching open document key).
        rel_path: PathBuf,
    },
    /// An external source file (e.g. attached JDK/library sources).
    ExternalFile {
        /// Absolute file path on disk.
        path: PathBuf,
        /// Whether the document must be opened read-only.
        read_only: bool,
    },
    /// A compiled library / JDK class decompiled on demand (always read-only).
    DecompiledClass {
        /// Fully qualified binary class name (e.g. `java.lang.String`).
        fqcn: String,
        /// Persistent cache file under `~/.cache/kova/decompiled/`.
        cache_file: PathBuf,
        /// Decompiled Java source text.
        source_text: String,
    },
}

/// Outcome returned by the host [`DefinitionSink`] for a [`DefinitionRequest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DefinitionOutcome {
    /// A declaration was resolved at 1-based `(line, column)`.
    Found {
        /// Target document to open/focus.
        target: DefinitionTargetKind,
        /// 1-based line number of the declaration.
        line: usize,
        /// 1-based character column of the declaration.
        column: usize,
        /// Resolved symbol name.
        symbol_name: String,
    },
    /// Neither Level-1 workspace search nor LSP found a declaration for `symbol_name`.
    NotFound {
        /// Identifier that was queried.
        symbol_name: String,
    },
    /// Cursor was not positioned on a navigable identifier.
    NoSymbolAtCursor,
    /// Resolution failed with a diagnostic message.
    Error(String),
}

/// Callback that resolves a [`DefinitionRequest`] off the UI thread (`KOVA-051`).
pub type DefinitionSink = Arc<dyn Fn(DefinitionRequest) + Send + Sync>;

/// Request to compute code-completion proposals at `cursor_byte` (`KOVA-052`),
/// dispatched to a host [`CompletionSink`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionRequest {
    /// Monotonic request identifier so stale async replies can be discarded.
    pub request_id: u64,
    /// Open workspace root directory, if any.
    pub project_root: Option<PathBuf>,
    /// Active document key (project-relative inside workspace, or absolute outside).
    pub source_path: PathBuf,
    /// Full text snapshot of the active document.
    pub source_text: String,
    /// Byte offset of the caret when completion was requested.
    pub cursor_byte: usize,
    /// Trigger kind (`Invoked` for `Ctrl+Space` or `AutoChar('.')` / `AutoChar(':')`).
    pub trigger_kind: CompletionTriggerKind,
    /// In-memory contents of currently open buffers.
    pub open_buffers: Vec<(PathBuf, String)>,
    /// Project-relative paths from the workspace tree.
    pub workspace_files: Vec<PathBuf>,
}

/// Outcome returned by the host [`CompletionSink`] for a [`CompletionRequest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompletionOutcome {
    /// Proposals ready for display (either immediate Level 1 or merged Level 2 `jdt.ls`).
    Ready {
        /// Document byte offset where the replacement token starts (`anchor_byte..caret_byte`).
        anchor_byte: usize,
        /// Whether this session is a `::` method reference in Java/Kotlin.
        is_method_reference: bool,
        /// Identifier prefix already typed between `anchor_byte` and `cursor_byte`.
        initial_prefix: String,
        /// Proposals returned for this stage.
        proposals: Vec<CompletionProposal>,
        /// `true` when no further asynchronous stage (e.g. `jdt.ls`) will follow.
        is_final: bool,
        /// `true` when the host capped the result, so the popup must re-query on the next typed
        /// character instead of only refiltering locally (`KOVA-074`).
        is_incomplete: bool,
    },
    /// No proposals found for this stage.
    Empty {
        /// `true` when no further asynchronous stage will follow.
        is_final: bool,
    },
}

/// Callback that resolves a [`CompletionRequest`] off the UI thread (`KOVA-052`).
pub type CompletionSink = Arc<dyn Fn(CompletionRequest) + Send + Sync>;

/// Request to resolve Quick Documentation at `cursor_byte` (`KOVA-075`), dispatched to a host
/// [`HoverDocSink`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoverDocRequest {
    /// Monotonic request identifier so stale async replies can be discarded.
    pub request_id: u64,
    /// Open workspace root directory, if any.
    pub project_root: Option<PathBuf>,
    /// Active document key (project-relative inside workspace, or absolute outside).
    pub source_path: PathBuf,
    /// Full text snapshot of the active document.
    pub source_text: String,
    /// Byte offset of the identifier under the mouse pointer or caret.
    pub cursor_byte: usize,
    /// How this request was triggered (`MouseHover` or `Shortcut`).
    pub trigger: HoverDocTrigger,
    /// In-memory contents of currently open buffers.
    pub open_buffers: Vec<(PathBuf, String)>,
    /// Project-relative paths from the workspace tree.
    pub workspace_files: Vec<PathBuf>,
}

/// Outcome returned by the host [`HoverDocSink`] for a [`HoverDocRequest`] (`KOVA-075`).
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(
    clippy::large_enum_variant,
    reason = "Ready carries the single HoverQuickDoc payload without extra indirection"
)]
pub enum HoverDocOutcome {
    /// Quick Documentation resolved for `ident_range` (from Level 1/1.5 or Level 2 LSP).
    Ready {
        /// Documentation payload to render.
        doc: HoverQuickDoc,
        /// Byte range of the target identifier in `source_text`.
        ident_range: Range<usize>,
        /// `true` when no further asynchronous LSP update will follow.
        is_final: bool,
    },
    /// No documentation available for this stage.
    Empty {
        /// `true` when no further asynchronous LSP update will follow.
        is_final: bool,
    },
}

/// Callback that resolves a [`HoverDocRequest`] off the UI thread (`KOVA-075`).
pub type HoverDocSink = Arc<dyn Fn(HoverDocRequest) + Send + Sync>;

/// Request to resolve Parameter Info overloads at `cursor_byte` (`KOVA-077`), dispatched to a
/// host [`ParameterInfoSink`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParameterInfoRequest {
    /// Monotonic request identifier so stale async replies can be discarded.
    pub request_id: u64,
    /// Open workspace root directory, if any.
    pub project_root: Option<PathBuf>,
    /// Active document key (project-relative inside workspace, or absolute outside).
    pub source_path: PathBuf,
    /// Full text snapshot of the active document.
    pub source_text: String,
    /// Caret UTF-8 byte offset inside the call argument list.
    pub cursor_byte: usize,
    /// In-memory contents of currently open buffers.
    pub open_buffers: Vec<(PathBuf, String)>,
    /// Project-relative paths from the workspace tree.
    pub workspace_files: Vec<PathBuf>,
}

/// Outcome returned by the host [`ParameterInfoSink`] for a [`ParameterInfoRequest`] (`KOVA-077`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParameterInfoOutcome {
    /// Overload signatures resolved for the enclosing call site.
    Ready {
        /// UTF-8 byte offset of `(` in `source_text`.
        open_paren_byte: usize,
        /// UTF-8 byte offset of the matching `)`, if closed.
        close_paren_byte: Option<usize>,
        /// 0-based active parameter index counted from commas before `cursor_byte`.
        active_param_index: usize,
        /// Resolved overload signatures.
        signatures: Vec<ParameterInfoSignature>,
        /// Preferred active overload index (e.g. from LSP `signatureHelp`).
        active_signature: Option<usize>,
        /// `true` when no further asynchronous LSP update will follow.
        is_final: bool,
    },
    /// No enclosing call site or no overload signatures resolved for this stage.
    Empty {
        /// `true` when no further asynchronous LSP update will follow.
        is_final: bool,
    },
}

/// Callback that resolves a [`ParameterInfoRequest`] off the UI thread (`KOVA-077`).
pub type ParameterInfoSink = Arc<dyn Fn(ParameterInfoRequest) + Send + Sync>;

/// Request to resolve Quick Fix / Intention items at `cursor_byte` (`KOVA-081`),
/// dispatched to a host [`QuickFixSink`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickFixRequest {
    /// Monotonic request identifier so stale async replies can be discarded.
    pub request_id: u64,
    /// Open workspace root directory, if any.
    pub project_root: Option<PathBuf>,
    /// Active document key (project-relative inside workspace, or absolute outside).
    pub source_path: PathBuf,
    /// Full text snapshot of the active document.
    pub source_text: String,
    /// Byte offset of the caret or clicked diagnostic.
    pub cursor_byte: usize,
    /// In-memory contents of currently open buffers.
    pub open_buffers: Vec<(PathBuf, String)>,
    /// Project-relative paths from the workspace tree.
    pub workspace_files: Vec<PathBuf>,
}

/// Outcome returned by the host [`QuickFixSink`] for a [`QuickFixRequest`] (`KOVA-081`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuickFixOutcome {
    /// Quick Fix items ready for display (Level 1 immediate or Level 2 LSP merged).
    Ready {
        /// Document byte offset where the popup anchors.
        anchor_byte: usize,
        /// Resolved Quick Fix items.
        items: Vec<QuickFixItem>,
        /// `true` when no further asynchronous LSP stage will follow.
        is_final: bool,
    },
    /// No Quick Fix items produced for this stage.
    Empty {
        /// `true` when no further asynchronous LSP stage will follow.
        is_final: bool,
    },
}

/// Callback that resolves a [`QuickFixRequest`] off the UI thread (`KOVA-081`).
pub type QuickFixSink = Arc<dyn Fn(QuickFixRequest) + Send + Sync>;

/// Request to resolve & execute a lazy LSP `CodeActionChoice` via `apply_code_action` (`KOVA-081`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickFixExecuteRequest {
    /// Request identifier that produced the LSP code action.
    pub request_id: u64,
    /// Index of the action inside the host's cached LSP choices for `request_id`.
    pub lsp_action_index: usize,
    /// Active document key.
    pub source_path: PathBuf,
    /// Open workspace root directory, if any.
    pub project_root: Option<PathBuf>,
}

/// Outcome of executing a lazy LSP code action (`KOVA-081`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickFixExecuteOutcome {
    /// Active document key the edits target.
    pub source_path: PathBuf,
    /// Edits to apply atomically to the active buffer.
    pub edits: Vec<CompletionTextEdit>,
    /// Optional status notice or error message.
    pub message: Option<String>,
}

/// Callback that executes a lazy LSP code action off the UI thread (`KOVA-081`).
pub type QuickFixExecuteSink = Arc<dyn Fn(QuickFixExecuteRequest) + Send + Sync>;

/// Request to run fast local semantic analysis on a Java/Kotlin buffer off the UI thread (`KOVA-076`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalAnalysisRequest {
    /// Monotonic request identifier so stale async replies can be discarded.
    pub request_id: u64,
    /// Open workspace root directory, if any.
    pub project_root: Option<PathBuf>,
    /// Active document key (project-relative inside workspace, or absolute outside).
    pub source_path: PathBuf,
    /// Buffer revision (`BufferSnapshot::version().as_u64()`) that produced `source_text`.
    pub revision: u64,
    /// Full text snapshot of the analyzed document.
    pub source_text: String,
    /// In-memory contents of currently open buffers.
    pub open_buffers: Vec<(PathBuf, String)>,
    /// Project-relative paths from the workspace tree.
    pub workspace_files: Vec<PathBuf>,
}

/// Callback that performs fast local semantic analysis off the UI thread (`KOVA-076`).
pub type LocalAnalysisSink = Arc<dyn Fn(LocalAnalysisRequest) + Send + Sync>;

/// Severity of the transient status-bar message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusKind {
    /// Neutral information (`Saving…`, `Saved`, `New file`).
    Info,
    /// Recoverable problem (e.g. invalid `settings.toml`).
    Warning,
    /// I/O failure.
    Error,
}

/// Lifecycle of the document's persistence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveStatus {
    /// Nothing to report.
    Idle,
    /// A save is running in the background.
    Saving,
    /// The last save succeeded.
    Saved,
    /// The last save failed with the given message.
    Failed(String),
}

/// What the shell should do after `Save` was triggered.
#[derive(Debug, Clone)]
pub enum SaveAction {
    /// Dispatch the request to the [`SaveSink`].
    Dispatch(SaveRequest),
    /// A save is already running; another one is queued after it completes.
    Queued,
    /// The document has no path yet (*Untitled*).
    NeedsPath,
}

/// Persistence state of one open document (one per file, shared by every tab and split).
#[derive(Clone, PartialEq, Eq)]
pub struct DocumentState {
    /// File path, or `None` for an *Untitled* buffer.
    pub path: Option<PathBuf>,
    /// Buffer revision at load time or after the last successful save.
    pub saved_revision: u64,
    /// Revision currently being written in the background.
    pub save_in_flight: Option<u64>,
    /// Message of the last I/O error, if any.
    pub last_io_error: Option<String>,
    /// `true` when the file did not exist on disk when it was opened.
    pub is_new_file: bool,
    generation: u64,
    save_queued: bool,
    status: SaveStatus,
}

impl fmt::Debug for DocumentState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DocumentState")
            .field("path", &self.path)
            .field("saved_revision", &self.saved_revision)
            .field("save_in_flight", &self.save_in_flight)
            .field("last_io_error", &self.last_io_error)
            .field("is_new_file", &self.is_new_file)
            .field("generation", &self.generation)
            .field("status", &self.status)
            .finish_non_exhaustive()
    }
}

impl Default for DocumentState {
    fn default() -> Self {
        Self::untitled()
    }
}

impl DocumentState {
    /// Creates an *Untitled* document at revision `0`.
    #[must_use]
    pub const fn untitled() -> Self {
        Self {
            path: None,
            saved_revision: 0,
            save_in_flight: None,
            last_io_error: None,
            is_new_file: false,
            generation: 0,
            save_queued: false,
            status: SaveStatus::Idle,
        }
    }

    /// Creates the state of a document loaded at `revision` and backed by `path`
    /// (`None` for in-memory documents such as the welcome buffer).
    #[must_use]
    pub fn opened(path: Option<PathBuf>, revision: u64, is_new_file: bool) -> Self {
        let mut doc = Self::untitled();
        doc.reset_for(path, revision, is_new_file);
        doc
    }

    /// Resets the state for a newly loaded buffer at `revision` backed by `path`.
    pub fn reset_for(&mut self, path: Option<PathBuf>, revision: u64, is_new_file: bool) {
        self.path = path;
        self.saved_revision = revision;
        self.save_in_flight = None;
        self.last_io_error = None;
        self.is_new_file = is_new_file;
        self.generation = next_generation();
        self.save_queued = false;
        self.status = SaveStatus::Idle;
    }

    /// Returns the current document generation.
    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// Returns the [`SaveTicket`] currently in flight for this document, if any.
    #[must_use]
    pub const fn in_flight_ticket(&self) -> Option<SaveTicket> {
        match self.save_in_flight {
            Some(revision) => Some(SaveTicket {
                generation: self.generation,
                revision,
            }),
            None => None,
        }
    }

    /// Returns `true` when `current_revision` differs from the last saved revision.
    #[must_use]
    pub const fn is_dirty(&self, current_revision: u64) -> bool {
        current_revision != self.saved_revision
    }

    /// Returns the persistence status.
    #[must_use]
    pub const fn status(&self) -> &SaveStatus {
        &self.status
    }

    /// Returns the file name for tabs and window titles (`Untitled` without a path).
    #[must_use]
    pub fn display_name(&self) -> String {
        self.path.as_deref().and_then(Path::file_name).map_or_else(
            || "Untitled".to_owned(),
            |n| n.to_string_lossy().into_owned(),
        )
    }

    /// Formats the window title, e.g. `Main.java • — Kova` when dirty.
    #[must_use]
    pub fn window_title(&self, current_revision: u64) -> String {
        if self.is_dirty(current_revision) {
            format!("{} • — Kova", self.display_name())
        } else {
            format!("{} — Kova", self.display_name())
        }
    }

    /// Returns the status-bar text and severity describing the document.
    #[must_use]
    pub fn status_label(&self) -> (StatusKind, String) {
        match &self.status {
            SaveStatus::Saving => (StatusKind::Info, "Saving…".to_owned()),
            SaveStatus::Saved => (StatusKind::Info, "Saved".to_owned()),
            SaveStatus::Failed(message) => (StatusKind::Error, message.clone()),
            SaveStatus::Idle if self.is_new_file => (
                StatusKind::Info,
                format!("New file · {}", self.display_name()),
            ),
            SaveStatus::Idle => (StatusKind::Info, "Ready".to_owned()),
        }
    }

    /// Assigns a path to an *Untitled* document (e.g. after a *Save As* prompt).
    pub fn set_path(&mut self, path: PathBuf) {
        self.path = Some(path);
        self.is_new_file = true;
    }

    /// Records a non-save failure (e.g. the CLI file could not be read).
    pub fn set_error(&mut self, message: String) {
        self.last_io_error = Some(message.clone());
        self.status = SaveStatus::Failed(message);
    }

    /// Starts a save of `snapshot`, or queues one when a save is already in flight.
    pub fn begin_save(&mut self, snapshot: BufferSnapshot) -> SaveAction {
        let Some(path) = self.path.clone() else {
            return SaveAction::NeedsPath;
        };
        if self.save_in_flight.is_some() {
            self.save_queued = true;
            return SaveAction::Queued;
        }
        let revision = snapshot.version().as_u64();
        self.save_in_flight = Some(revision);
        self.status = SaveStatus::Saving;
        SaveAction::Dispatch(SaveRequest {
            path,
            snapshot,
            ticket: SaveTicket {
                generation: self.generation,
                revision,
            },
            project_root: None,
            format_on_save: false,
        })
    }

    /// Updates the recorded clean revision after a post-save buffer synchronization (e.g. Format
    /// on Save applying formatted text back into the open buffer, `KOVA-129`).
    pub const fn mark_saved_revision(&mut self, revision: u64) {
        self.saved_revision = revision;
    }

    /// Applies the result of a background save.
    ///
    /// Returns `true` when a queued save should be dispatched now (call
    /// [`Self::begin_save`] again with a fresh snapshot). Results from a previous
    /// generation (a different buffer was loaded meanwhile) are ignored.
    pub fn finish_save(&mut self, ticket: SaveTicket, result: Result<(), String>) -> bool {
        if ticket.generation != self.generation || self.save_in_flight != Some(ticket.revision) {
            return false;
        }
        self.save_in_flight = None;
        match result {
            Ok(()) => {
                // Edits made while saving keep the document dirty: `saved_revision = R`
                // while the live buffer is already at `R + k`.
                self.saved_revision = ticket.revision;
                self.last_io_error = None;
                self.is_new_file = false;
                self.status = SaveStatus::Saved;
            }
            Err(message) => {
                self.last_io_error = Some(message.clone());
                self.status = SaveStatus::Failed(message);
                self.save_queued = false;
                return false;
            }
        }
        std::mem::take(&mut self.save_queued)
    }
}

#[cfg(test)]
mod tests {
    use kova_buffer::Buffer;

    use super::*;

    fn dispatch(doc: &mut DocumentState, buffer: &Buffer) -> SaveRequest {
        match doc.begin_save(buffer.snapshot()) {
            SaveAction::Dispatch(req) => req,
            other => panic!("expected dispatch, got {other:?}"),
        }
    }

    #[test]
    fn documents_get_distinct_generations() {
        let a = DocumentState::opened(Some("/p/A.java".into()), 0, false);
        let b = DocumentState::opened(Some("/p/B.java".into()), 0, false);
        assert_ne!(a.generation(), b.generation());
        assert_ne!(a.generation(), DocumentState::untitled().generation());
    }

    #[test]
    fn untitled_requires_a_path() {
        let mut doc = DocumentState::untitled();
        assert_eq!(doc.display_name(), "Untitled");
        assert!(matches!(
            doc.begin_save(Buffer::new().snapshot()),
            SaveAction::NeedsPath
        ));
        assert_eq!(doc.status_label(), (StatusKind::Info, "Ready".to_owned()));
    }

    #[test]
    fn save_clears_dirty_and_reports_saved() {
        let mut buffer = Buffer::from_text("class A {}\n");
        let mut doc = DocumentState::untitled();
        doc.reset_for(Some("/p/A.java".into()), buffer.version().as_u64(), false);
        assert!(!doc.is_dirty(buffer.version().as_u64()));

        buffer.apply_edit(0..0, "// x\n").expect("edit");
        let now = buffer.version().as_u64();
        assert!(doc.is_dirty(now));
        assert_eq!(doc.window_title(now), "A.java • — Kova");

        let req = dispatch(&mut doc, &buffer);
        assert_eq!(req.path, PathBuf::from("/p/A.java"));
        assert_eq!(doc.status_label().1, "Saving…");
        assert!(!doc.finish_save(req.ticket, Ok(())));
        assert!(!doc.is_dirty(now));
        assert_eq!(doc.status_label().1, "Saved");
        assert_eq!(doc.window_title(now), "A.java — Kova");
    }

    #[test]
    fn edits_during_save_keep_document_dirty() {
        let mut buffer = Buffer::from_text("a");
        let mut doc = DocumentState::untitled();
        doc.reset_for(Some("/p/a.txt".into()), 0, false);
        buffer.apply_edit(1..1, "b").expect("edit");
        let req = dispatch(&mut doc, &buffer);

        // User keeps typing while tokio writes revision R.
        buffer.apply_edit(2..2, "c").expect("edit");
        assert!(matches!(
            doc.begin_save(buffer.snapshot()),
            SaveAction::Queued
        ));
        let should_resave = doc.finish_save(req.ticket, Ok(()));
        assert_eq!(doc.saved_revision, req.ticket.revision);
        assert!(doc.is_dirty(buffer.version().as_u64()));
        assert!(should_resave, "queued save must be re-dispatched");

        let req2 = dispatch(&mut doc, &buffer);
        assert!(!doc.finish_save(req2.ticket, Ok(())));
        assert!(!doc.is_dirty(buffer.version().as_u64()));
    }

    #[test]
    fn failed_save_keeps_dirty_and_stale_results_are_ignored() {
        let mut buffer = Buffer::from_text("x");
        let mut doc = DocumentState::untitled();
        doc.reset_for(Some("/ro/x.txt".into()), 0, true);
        assert_eq!(doc.status_label().1, "New file · x.txt");
        buffer.apply_edit(0..0, "y").expect("edit");

        let req = dispatch(&mut doc, &buffer);
        doc.finish_save(req.ticket, Err("permission denied".to_owned()));
        assert!(doc.is_dirty(buffer.version().as_u64()));
        assert_eq!(
            doc.status_label(),
            (StatusKind::Error, "permission denied".to_owned())
        );
        assert_eq!(doc.last_io_error.as_deref(), Some("permission denied"));

        let req = dispatch(&mut doc, &buffer);
        doc.reset_for(Some("/p/other.txt".into()), 0, false);
        assert!(!doc.finish_save(req.ticket, Ok(())));
        assert_eq!(doc.saved_revision, 0);
        assert_eq!(*doc.status(), SaveStatus::Idle);
    }
}
