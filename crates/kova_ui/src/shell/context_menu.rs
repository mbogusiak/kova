//! Floating right-click context menu for the editor and *Project* tree (`KOVA-063`).
//!
//! Menu construction, label truncation, viewport clamping, and keyboard navigation live in the
//! headless [`ContextMenuModel`] layer so they are covered by unit tests without a GPUI window.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use crate::controls::TextInputState;
use crate::git::DiffSource;
use gpui::{
    Bounds, ClickEvent, ClipboardItem, Context, Div, InteractiveElement as _, Keystroke,
    MouseButton, MouseDownEvent, ParentElement as _, Pixels, Point, Stateful,
    StatefulInteractiveElement as _, Styled as _, Window, canvas, div, px,
};
use kova_buffer::Buffer;
use kova_syntax::{
    EntryPoint, EntryPointKind, LanguageRegistry, SyntaxEngine, SyntaxEngineConfig,
    detect_entry_points, detect_language,
};
use kova_tools::git::{GitContextOperation, GitResetMode};

use super::{NewEntryKind, Palette, WorkspaceShell, line_comment_prefix};
use crate::database::explorer::{DB_JUMP_TO_DATA_LIMIT, DbNodeKey};
use crate::database::export::ExportFormat;
use crate::database::{ConnectionStatus, DataSourceId, DatabaseCommand, DbObjectKind};
use crate::dock::project_tree::{
    fallback_fqcn_for_test_file, is_test_file_path, test_package_for_dir,
};
use crate::dock::{DockToolId, FocusedRegion, render_run_play_icon, render_tool_icon};
use crate::document::StatusKind;
use crate::editor::syntax::EnclosingEntryPoints;
use crate::theme::{KovaTheme, hsla_from_rgba};

/// Fixed width of the floating context menu in logical pixels.
pub(super) const CONTEXT_MENU_WIDTH_PX: f32 = 272.0;
/// Height of a single clickable menu row in logical pixels.
pub(super) const CONTEXT_MENU_ROW_HEIGHT_PX: f32 = 26.0;
/// Height of a horizontal separator slot in logical pixels.
pub(super) const CONTEXT_MENU_SEPARATOR_HEIGHT_PX: f32 = 9.0;
/// Inner container padding of the popup card in logical pixels.
pub(super) const CONTEXT_MENU_PADDING_PX: f32 = 4.0;
/// Minimum margin kept from viewport edges when clamping popup origin.
pub(super) const CONTEXT_MENU_EDGE_MARGIN_PX: f32 = 8.0;
/// Maximum characters for a method/class/node name in a menu label before truncation.
pub(super) const CONTEXT_MENU_MAX_NAME_CHARS: usize = 44;

/// Leading icon shown beside a context-menu action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum ContextMenuIcon {
    /// Green play triangle (`Run` / `Send`).
    Run,
    /// Debugger bug glyph (`Debug`).
    Debug,
    /// Git operation glyph.
    Git,
    /// Empty leading gutter slot (keeps action labels aligned).
    None,
}

/// Concrete action triggered by clicking or pressing `Enter` on a context-menu row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ContextMenuAction {
    /// Opens the Git submenu for the clicked target.
    OpenGitSubmenu(GitContextTarget),
    /// Runs an entry from the Git submenu.
    Git(GitContextCommand, GitContextTarget),
    /// Run a detected entry point (`JvmTestMethod`, `JvmTestClass`, `main`, `.http`).
    RunEntryPoint(EntryPoint),
    /// Debug a detected JVM entry point (`JvmTestMethod`, `JvmTestClass`, `main`).
    DebugEntryPoint(EntryPoint),
    /// Jump to definition at the right-clicked UTF-8 byte offset.
    EditorGoToDefinition(usize),
    /// Find usages (project-wide search) for the symbol at the right-clicked byte offset.
    EditorFindUsages(usize),
    /// Open the Refactor This menu (`⇧F6` / `⌃T`).
    EditorRefactor,
    /// Cut active selection/line to clipboard.
    EditorCut,
    /// Copy active selection/line to clipboard.
    EditorCopy,
    /// Paste plain text from clipboard at active cursor.
    EditorPaste,
    /// Toggle line comment for active selection/line.
    EditorToggleLineComment,
    /// Reformat active buffer.
    EditorReformatCode,
    /// Copy the workspace-relative path of the clicked file/node to the clipboard.
    CopyRelativePath(PathBuf),
    /// Copy `rel/path:line` reference to the clipboard.
    CopyPathWithLine(PathBuf, usize),
    /// Open the target file in the OS default external application (`open` / `xdg-open`).
    OpenInExternalApp(PathBuf),
    /// Save a local Shadow Checkpoint snapshot (`Local History`).
    LocalHistorySaveCheckpoint,
    /// Restore the latest local Shadow Checkpoint snapshot (`Local History`).
    LocalHistoryRestoreLatest,
    /// Adjust zoom mode on an open image preview tab.
    ImageZoom {
        /// Pane containing the image tab.
        pane_id: crate::dock::PaneId,
        /// Target image tab identifier.
        tab_id: crate::dock::TabId,
        /// Desired zoom mode.
        mode: super::image_viewer::ImageZoomMode,
    },
    /// Toggle checkerboard transparency backdrop on an open image preview tab.
    ImageToggleChessboard {
        /// Pane containing the image tab.
        pane_id: crate::dock::PaneId,
        /// Target image tab identifier.
        tab_id: crate::dock::TabId,
    },
    /// Run all tests in the selected *Project* tree file or directory.
    ProjectRunTests {
        /// Project-relative path of the clicked node (empty for project root).
        rel_path: PathBuf,
        /// Whether the clicked node is a directory.
        is_dir: bool,
        /// Display name shown in the *Test Runner* tab.
        label: String,
    },
    /// Open the inline `New File` modal anchored to the clicked node.
    ProjectNewFile,
    /// Open the inline `New Folder` modal anchored to the clicked node.
    ProjectNewFolder,
    /// Copy the full (or demo-relative) path of the clicked node to the clipboard.
    ProjectCopyPath(PathBuf),
    /// Reveal the clicked node in the OS file manager (`Finder` / `Explorer` / file manager).
    ProjectRevealInFinder(PathBuf),
    /// Execute `SELECT * FROM <table> LIMIT 100` for a database table or view (`KOVA-067`).
    DbJumpToData {
        /// Owning data source.
        source_id: DataSourceId,
        /// Optional schema name.
        schema: Option<String>,
        /// Target table or view name.
        table: String,
    },
    /// Generate a DDL script for a database object (`KOVA-067`).
    DbGenerateDdl {
        /// Owning data source.
        source_id: DataSourceId,
        /// Object kind.
        object_kind: DbObjectKind,
        /// Optional schema name.
        schema: Option<String>,
        /// Object name.
        name: String,
    },
    /// Resolve DDL for the selected schema/object and route it to the active worktree agent (`KOVA-107`).
    DbSendDdlToAgent {
        /// Owning data source.
        source_id: DataSourceId,
        /// Object kind.
        object_kind: DbObjectKind,
        /// Optional schema name.
        schema: Option<String>,
        /// Object name.
        name: String,
    },
    /// Open or focus a SQL Query Console for a data source / schema (`KOVA-067`).
    DbOpenQueryConsole {
        /// Owning data source.
        source_id: DataSourceId,
        /// Optional preselected schema.
        default_schema: Option<String>,
    },
    /// Copy the dialect-quoted qualified name or simple name to the clipboard (`KOVA-067`).
    DbCopyQualifiedName(String),
    /// Refresh metadata for the clicked database node (`KOVA-067`).
    DbRefresh(DbNodeKey),
    /// Connect to a data source (`KOVA-067`).
    DbConnect(DataSourceId),
    /// Disconnect from a data source (`KOVA-067`).
    DbDisconnect(DataSourceId),
    /// Open `Data Source Properties` modal for editing (`KOVA-067`).
    DbProperties(DataSourceId),
    /// Duplicate an existing data source configuration (`KOVA-067`).
    DbDuplicateSource(DataSourceId),
    /// Remove a configured data source (`KOVA-067`).
    DbRemoveSource(DataSourceId),
    /// Open the Value Inspector drawer for `(vis_row, col_idx)` (`KOVA-069`).
    DbGridInspect {
        /// Visual row index.
        vis_row: usize,
        /// Column index.
        col_idx: usize,
    },
    /// Start inline cell editing at `(vis_row, col_idx)`.
    DbGridEditCell {
        /// Visual row index.
        vis_row: usize,
        /// Column index.
        col_idx: usize,
    },
    /// Set cell `(vis_row, col_idx)` to SQL `NULL`.
    DbGridSetNull {
        /// Visual row index.
        vis_row: usize,
        /// Column index.
        col_idx: usize,
    },
    /// Revert uncommitted edit on cell `(vis_row, col_idx)`.
    DbGridRevertCell {
        /// Visual row index.
        vis_row: usize,
        /// Column index.
        col_idx: usize,
    },
    /// Copy single cell value `(vis_row, col_idx)` to clipboard.
    DbGridCopyCell {
        /// Visual row index.
        vis_row: usize,
        /// Column index.
        col_idx: usize,
    },
    /// Copy selected/clicked rows in TSV, CSV, JSON, SQL INSERT, or Markdown.
    DbGridCopyFormat {
        /// Export format (`None` means TSV).
        format: Option<ExportFormat>,
    },
    /// Copy column name `col_name` to clipboard.
    DbGridCopyColumnName(String),
    /// Set local filter to `col:value` for the clicked cell.
    DbGridFilterByValue {
        /// Column name.
        column_name: String,
        /// Cell compact display text.
        value_text: String,
    },
    /// Append a new `INSERT` draft row.
    DbGridAddRow,
    /// Mark selected rows for deletion (or remove inserted draft rows).
    DbGridDeleteRows,
}

/// Repository-relative target captured when the parent menu opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct GitContextTarget {
    path: Option<String>,
    selection: Option<String>,
}

/// Git submenu commands in reference-screen order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum GitContextCommand {
    CommitFile,
    Add,
    Blame,
    ShowDiff,
    CompareRevision,
    CompareBranch,
    ShowHistory,
    ShowSelectionHistory,
    ShowCurrentRevision,
    Rollback,
    Push,
    Pull,
    Fetch,
    Merge,
    Rebase,
    Branches,
    NewBranch,
    NewTag,
    ResetHead,
    Stash,
    Unstash,
    OpenOnRemote,
    ShowRemotes,
}

const GIT_MENU_ROWS: &[(GitContextCommand, &str, &str, Option<&str>)] = &[
    (
        GitContextCommand::CommitFile,
        "commit-file",
        "Commit File...",
        None,
    ),
    (GitContextCommand::Add, "add", "Add", Some("⌥⌘A")),
    (
        GitContextCommand::Blame,
        "blame",
        "Annotate with Git Blame",
        None,
    ),
    (
        GitContextCommand::ShowDiff,
        "show-diff",
        "Show Diff",
        Some("⌘D"),
    ),
    (
        GitContextCommand::CompareRevision,
        "compare-revision",
        "Compare with Revision...",
        None,
    ),
    (
        GitContextCommand::CompareBranch,
        "compare-branch",
        "Compare with Branch or Tag...",
        None,
    ),
    (
        GitContextCommand::ShowHistory,
        "show-history",
        "Show History",
        None,
    ),
    (
        GitContextCommand::ShowSelectionHistory,
        "selection-history",
        "Show History for Selection...",
        None,
    ),
    (
        GitContextCommand::ShowCurrentRevision,
        "current-revision",
        "Show Current Revision",
        None,
    ),
    (
        GitContextCommand::Rollback,
        "rollback",
        "Rollback...",
        Some("⌥⌘Z"),
    ),
    (GitContextCommand::Push, "push", "Push...", Some("⇧⌘K")),
    (GitContextCommand::Pull, "pull", "Pull...", None),
    (GitContextCommand::Fetch, "fetch", "Fetch", None),
    (GitContextCommand::Merge, "merge", "Merge...", None),
    (GitContextCommand::Rebase, "rebase", "Rebase...", None),
    (GitContextCommand::Branches, "branches", "Branches...", None),
    (
        GitContextCommand::NewBranch,
        "new-branch",
        "New Branch...",
        Some("⌥⌘N"),
    ),
    (GitContextCommand::NewTag, "new-tag", "New Tag...", None),
    (
        GitContextCommand::ResetHead,
        "reset-head",
        "Reset HEAD...",
        None,
    ),
    (GitContextCommand::Stash, "stash", "Stash Changes...", None),
    (
        GitContextCommand::Unstash,
        "unstash",
        "Unstash Changes...",
        None,
    ),
    (
        GitContextCommand::OpenOnRemote,
        "open-on-remote",
        "Open on GitHub / GitLab",
        None,
    ),
    (
        GitContextCommand::ShowRemotes,
        "show-remotes",
        "Show Remotes",
        None,
    ),
];

fn build_git_submenu(target: &GitContextTarget, macos: bool) -> Vec<ContextMenuItem> {
    let mut items = Vec::new();
    for (command, id, label, mac_shortcut) in GIT_MENU_ROWS {
        if matches!(
            command,
            GitContextCommand::Blame
                | GitContextCommand::Push
                | GitContextCommand::Merge
                | GitContextCommand::Branches
                | GitContextCommand::Stash
                | GitContextCommand::OpenOnRemote
        ) {
            items.push(ContextMenuItem::Separator);
        }
        let file_required = matches!(
            command,
            GitContextCommand::CommitFile
                | GitContextCommand::Add
                | GitContextCommand::Blame
                | GitContextCommand::ShowDiff
                | GitContextCommand::CompareRevision
                | GitContextCommand::CompareBranch
                | GitContextCommand::ShowHistory
                | GitContextCommand::ShowSelectionHistory
                | GitContextCommand::ShowCurrentRevision
                | GitContextCommand::Rollback
        );
        items.push(ContextMenuItem::Action {
            id,
            icon: ContextMenuIcon::Git,
            label: (*label).to_owned(),
            shortcut: if macos { *mac_shortcut } else { None },
            enabled: (!file_required || target.path.is_some())
                && (*command != GitContextCommand::ShowSelectionHistory
                    || target.selection.is_some()),
            action: ContextMenuAction::Git(*command, target.clone()),
        });
    }
    items
}

fn git_parent_item(target: GitContextTarget) -> ContextMenuItem {
    ContextMenuItem::Action {
        id: "git-submenu",
        icon: ContextMenuIcon::Git,
        label: "Git  ›".to_owned(),
        shortcut: None,
        enabled: true,
        action: ContextMenuAction::OpenGitSubmenu(target),
    }
}

/// One focused text prompt for an operation requiring a revision, branch, or message.
#[derive(Debug, Clone)]
pub(super) struct GitPromptState {
    command: GitContextCommand,
    target: GitContextTarget,
    input: TextInputState,
}

impl GitPromptState {
    fn title(&self) -> &'static str {
        match self.command {
            GitContextCommand::CompareRevision => "Compare with Revision",
            GitContextCommand::CompareBranch => "Compare with Branch or Tag",
            GitContextCommand::Merge => "Merge Branch or Tag",
            GitContextCommand::Rebase => "Rebase onto Branch or Tag",
            GitContextCommand::NewTag => "New Tag Name (at HEAD)",
            GitContextCommand::ResetHead => "Reset HEAD (e.g. HEAD~1, soft HEAD~1, hard HEAD~1)",
            GitContextCommand::Stash => "Stash Changes (optional message)",
            GitContextCommand::Rollback => "Rollback Changes (type ROLLBACK)",
            _ => "Git",
        }
    }
}

/// Single entry inside a [`ContextMenuModel`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(
    clippy::large_enum_variant,
    reason = "menus hold at most ~15 short-lived items; boxing adds noise without benefit"
)]
pub(super) enum ContextMenuItem {
    /// Clickable row with optional icon and shortcut hint.
    Action {
        /// Stable element ID suffix.
        id: &'static str,
        /// Leading icon kind.
        icon: ContextMenuIcon,
        /// Menu item label.
        label: String,
        /// Right-aligned keyboard shortcut hint.
        shortcut: Option<&'static str>,
        /// Whether the item can be activated.
        enabled: bool,
        /// Action executed when triggered.
        action: ContextMenuAction,
    },
    /// Horizontal divider between logical groups.
    Separator,
}

impl ContextMenuItem {
    const fn is_enabled_action(&self) -> bool {
        matches!(self, Self::Action { enabled: true, .. })
    }
}

/// Input parameters for building an editor right-click context menu.
#[derive(Debug, Clone, Copy)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent enabled-state flags captured once when the menu opens"
)]
pub(super) struct EditorContextMenuInput<'a> {
    /// Narrowest entry points enclosing the clicked line.
    pub(super) enclosing: EnclosingEntryPoints<'a>,
    /// UTF-8 byte offset under the right-click pointer.
    pub(super) clicked_byte: usize,
    /// Whether `clicked_byte` sits on a navigable identifier.
    pub(super) can_go_to_definition: bool,
    /// Whether the editor buffer is read-only.
    pub(super) read_only: bool,
    /// Whether the clipboard currently contains non-empty text.
    pub(super) can_paste: bool,
    /// Whether the current platform uses macOS shortcut labels (`⌘`, `⌥`).
    pub(super) macos: bool,
}

/// Truncates `text` to at most `max_chars` Unicode scalar values, appending `…` when trimmed.
#[must_use]
pub(super) fn truncate_menu_label(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars || max_chars <= 1 {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Clamps a popup origin `(anchor.x, anchor.y)` so a popup of `(width, height)` stays inside
/// `viewport_px` with [`CONTEXT_MENU_EDGE_MARGIN_PX`] breathing room.
#[must_use]
pub(super) fn compute_context_menu_origin(
    anchor: (f32, f32),
    width: f32,
    height: f32,
    viewport_px: (f32, f32),
) -> (f32, f32) {
    let margin = CONTEXT_MENU_EDGE_MARGIN_PX;
    let max_x = (viewport_px.0 - width - margin).max(margin);
    let max_y = (viewport_px.1 - height - margin).max(margin);
    (anchor.0.clamp(margin, max_x), anchor.1.clamp(margin, max_y))
}

/// Builds the deterministic item list for an editor right-click context menu.
#[must_use]
pub(super) fn build_editor_context_menu(input: EditorContextMenuInput<'_>) -> Vec<ContextMenuItem> {
    let mut items = Vec::new();
    append_editor_run_debug_items(&mut items, input.enclosing);

    let (sc_def, sc_cut, sc_copy, sc_paste, sc_comment, sc_reformat) = if input.macos {
        ("⌘B", "⌘X", "⌘C", "⌘V", "⌘/", "⌥⌘L")
    } else {
        (
            "Ctrl+B",
            "Ctrl+X",
            "Ctrl+C",
            "Ctrl+V",
            "Ctrl+/",
            "Ctrl+Alt+L",
        )
    };

    items.push(ContextMenuItem::Action {
        id: "go-to-definition",
        icon: ContextMenuIcon::None,
        label: "Go to Definition".to_owned(),
        shortcut: Some(sc_def),
        enabled: input.can_go_to_definition,
        action: ContextMenuAction::EditorGoToDefinition(input.clicked_byte),
    });
    items.push(ContextMenuItem::Separator);
    items.push(ContextMenuItem::Action {
        id: "cut",
        icon: ContextMenuIcon::None,
        label: "Cut".to_owned(),
        shortcut: Some(sc_cut),
        enabled: !input.read_only,
        action: ContextMenuAction::EditorCut,
    });
    items.push(ContextMenuItem::Action {
        id: "copy",
        icon: ContextMenuIcon::None,
        label: "Copy".to_owned(),
        shortcut: Some(sc_copy),
        enabled: true,
        action: ContextMenuAction::EditorCopy,
    });
    items.push(ContextMenuItem::Action {
        id: "paste",
        icon: ContextMenuIcon::None,
        label: "Paste".to_owned(),
        shortcut: Some(sc_paste),
        enabled: !input.read_only && input.can_paste,
        action: ContextMenuAction::EditorPaste,
    });
    items.push(ContextMenuItem::Separator);
    items.push(ContextMenuItem::Action {
        id: "toggle-line-comment",
        icon: ContextMenuIcon::None,
        label: "Toggle Line Comment".to_owned(),
        shortcut: Some(sc_comment),
        enabled: !input.read_only,
        action: ContextMenuAction::EditorToggleLineComment,
    });
    items.push(ContextMenuItem::Action {
        id: "reformat-code",
        icon: ContextMenuIcon::None,
        label: "Reformat Code".to_owned(),
        shortcut: Some(sc_reformat),
        enabled: !input.read_only,
        action: ContextMenuAction::EditorReformatCode,
    });

    items
}

#[allow(
    clippy::too_many_lines,
    reason = "flat list of Run/Debug sections mirrors the spec's menu layout"
)]
fn append_editor_run_debug_items(
    items: &mut Vec<ContextMenuItem>,
    enclosing: EnclosingEntryPoints<'_>,
) {
    match (enclosing.method, enclosing.class) {
        (Some(method), class) => match method.kind {
            EntryPointKind::JvmTestMethod => {
                let raw_name = method.method_name.as_deref().unwrap_or(&method.label);
                let name = truncate_menu_label(raw_name, CONTEXT_MENU_MAX_NAME_CHARS);
                items.push(ContextMenuItem::Action {
                    id: "run-method",
                    icon: ContextMenuIcon::Run,
                    label: format!("Run '{name}'"),
                    shortcut: None,
                    enabled: true,
                    action: ContextMenuAction::RunEntryPoint(method.clone()),
                });
                items.push(ContextMenuItem::Action {
                    id: "debug-method",
                    icon: ContextMenuIcon::Debug,
                    label: format!("Debug '{name}'"),
                    shortcut: None,
                    enabled: true,
                    action: ContextMenuAction::DebugEntryPoint(method.clone()),
                });
                if let Some(cls) = class {
                    let cls_raw = cls.class_name.as_deref().unwrap_or(&cls.label);
                    let cls_name = truncate_menu_label(cls_raw, CONTEXT_MENU_MAX_NAME_CHARS);
                    items.push(ContextMenuItem::Action {
                        id: "run-class",
                        icon: ContextMenuIcon::Run,
                        label: format!("Run '{cls_name}'"),
                        shortcut: None,
                        enabled: true,
                        action: ContextMenuAction::RunEntryPoint(cls.clone()),
                    });
                    items.push(ContextMenuItem::Action {
                        id: "debug-class",
                        icon: ContextMenuIcon::Debug,
                        label: format!("Debug '{cls_name}'"),
                        shortcut: None,
                        enabled: true,
                        action: ContextMenuAction::DebugEntryPoint(cls.clone()),
                    });
                }
                items.push(ContextMenuItem::Separator);
            }
            EntryPointKind::DartTest => {
                let name = method.method_name.as_deref().unwrap_or(&method.label);
                let name = truncate_menu_label(name, CONTEXT_MENU_MAX_NAME_CHARS);
                items.push(ContextMenuItem::Action {
                    id: "run-dart-test",
                    icon: ContextMenuIcon::Run,
                    label: format!("Run '{name}'"),
                    shortcut: None,
                    enabled: true,
                    action: ContextMenuAction::RunEntryPoint(method.clone()),
                });
                items.push(ContextMenuItem::Separator);
            }
            EntryPointKind::JsTestCase => {
                let name = method.method_name.as_deref().unwrap_or(&method.label);
                let name = truncate_menu_label(name, CONTEXT_MENU_MAX_NAME_CHARS);
                items.push(ContextMenuItem::Action {
                    id: "run-js-test",
                    icon: ContextMenuIcon::Run,
                    label: format!("Run '{name}'"),
                    shortcut: None,
                    enabled: true,
                    action: ContextMenuAction::RunEntryPoint(method.clone()),
                });
                items.push(ContextMenuItem::Action {
                    id: "debug-js-test",
                    icon: ContextMenuIcon::Debug,
                    label: format!("Debug '{name}'"),
                    shortcut: None,
                    enabled: true,
                    action: ContextMenuAction::DebugEntryPoint(method.clone()),
                });
                if let Some(suite) = class {
                    let suite_raw = suite.class_name.as_deref().unwrap_or(&suite.label);
                    let suite_name = truncate_menu_label(suite_raw, CONTEXT_MENU_MAX_NAME_CHARS);
                    items.push(ContextMenuItem::Action {
                        id: "run-js-suite",
                        icon: ContextMenuIcon::Run,
                        label: format!("Run '{suite_name}'"),
                        shortcut: None,
                        enabled: true,
                        action: ContextMenuAction::RunEntryPoint(suite.clone()),
                    });
                    items.push(ContextMenuItem::Action {
                        id: "debug-js-suite",
                        icon: ContextMenuIcon::Debug,
                        label: format!("Debug '{suite_name}'"),
                        shortcut: None,
                        enabled: true,
                        action: ContextMenuAction::DebugEntryPoint(suite.clone()),
                    });
                }
                items.push(ContextMenuItem::Separator);
            }
            EntryPointKind::JavaMain | EntryPointKind::KotlinMain => {
                let main_name = match method.class_name.as_deref().filter(|s| !s.is_empty()) {
                    Some(cls) => format!("{cls}.main()"),
                    None => "main()".to_owned(),
                };
                let main_name = truncate_menu_label(&main_name, CONTEXT_MENU_MAX_NAME_CHARS);
                items.push(ContextMenuItem::Action {
                    id: "run-main",
                    icon: ContextMenuIcon::Run,
                    label: format!("Run '{main_name}'"),
                    shortcut: None,
                    enabled: true,
                    action: ContextMenuAction::RunEntryPoint(method.clone()),
                });
                items.push(ContextMenuItem::Action {
                    id: "debug-main",
                    icon: ContextMenuIcon::Debug,
                    label: format!("Debug '{main_name}'"),
                    shortcut: None,
                    enabled: true,
                    action: ContextMenuAction::DebugEntryPoint(method.clone()),
                });
                items.push(ContextMenuItem::Separator);
            }
            EntryPointKind::HttpRequest => {
                let summary = match (&method.http_method, &method.http_url) {
                    (Some(m), Some(u)) => format!("{m} {u}"),
                    _ => method.label.clone(),
                };
                let summary = truncate_menu_label(&summary, CONTEXT_MENU_MAX_NAME_CHARS);
                items.push(ContextMenuItem::Action {
                    id: "send-http",
                    icon: ContextMenuIcon::Run,
                    label: format!("Send '{summary}'"),
                    shortcut: None,
                    enabled: true,
                    action: ContextMenuAction::RunEntryPoint(method.clone()),
                });
                items.push(ContextMenuItem::Separator);
            }
            EntryPointKind::SqlStatement => {
                let summary = truncate_menu_label(&method.label, CONTEXT_MENU_MAX_NAME_CHARS);
                items.push(ContextMenuItem::Action {
                    id: "run-sql",
                    icon: ContextMenuIcon::Run,
                    label: format!("Execute '{summary}'"),
                    shortcut: None,
                    enabled: true,
                    action: ContextMenuAction::RunEntryPoint(method.clone()),
                });
                items.push(ContextMenuItem::Separator);
            }
            EntryPointKind::JvmTestClass | EntryPointKind::JsTestSuite => {}
        },
        (None, Some(cls)) => {
            let cls_raw = cls.class_name.as_deref().unwrap_or(&cls.label);
            let cls_name = truncate_menu_label(cls_raw, CONTEXT_MENU_MAX_NAME_CHARS);
            items.push(ContextMenuItem::Action {
                id: "run-class",
                icon: ContextMenuIcon::Run,
                label: format!("Run '{cls_name}'"),
                shortcut: None,
                enabled: true,
                action: ContextMenuAction::RunEntryPoint(cls.clone()),
            });
            items.push(ContextMenuItem::Action {
                id: "debug-class",
                icon: ContextMenuIcon::Debug,
                label: format!("Debug '{cls_name}'"),
                shortcut: None,
                enabled: true,
                action: ContextMenuAction::DebugEntryPoint(cls.clone()),
            });
            items.push(ContextMenuItem::Separator);
        }
        (None, None) => {}
    }
}

/// Builds the deterministic item list for a *Project* tree right-click context menu.
#[must_use]
#[allow(
    clippy::fn_params_excessive_bools,
    reason = "node kind and platform flags are independent inputs of a pure builder"
)]
pub(super) fn build_project_tree_context_menu(
    rel_path: PathBuf,
    node_name: &str,
    is_dir: bool,
    is_test: bool,
    macos: bool,
    windows: bool,
) -> Vec<ContextMenuItem> {
    let mut items = Vec::new();
    if is_test {
        let short_name = truncate_menu_label(node_name, CONTEXT_MENU_MAX_NAME_CHARS);
        items.push(ContextMenuItem::Action {
            id: "project-run-tests",
            icon: ContextMenuIcon::Run,
            label: format!("Run Tests in '{short_name}'"),
            shortcut: None,
            enabled: true,
            action: ContextMenuAction::ProjectRunTests {
                rel_path: rel_path.clone(),
                is_dir,
                label: node_name.to_owned(),
            },
        });
        items.push(ContextMenuItem::Separator);
    }

    items.push(ContextMenuItem::Action {
        id: "project-new-file",
        icon: ContextMenuIcon::None,
        label: "New File...".to_owned(),
        shortcut: None,
        enabled: true,
        action: ContextMenuAction::ProjectNewFile,
    });
    items.push(ContextMenuItem::Action {
        id: "project-new-folder",
        icon: ContextMenuIcon::None,
        label: "New Folder...".to_owned(),
        shortcut: None,
        enabled: true,
        action: ContextMenuAction::ProjectNewFolder,
    });
    items.push(ContextMenuItem::Separator);
    items.push(ContextMenuItem::Action {
        id: "project-copy-path",
        icon: ContextMenuIcon::None,
        label: "Copy Path".to_owned(),
        shortcut: None,
        enabled: true,
        action: ContextMenuAction::ProjectCopyPath(rel_path.clone()),
    });
    items.push(ContextMenuItem::Action {
        id: "project-copy-rel-path",
        icon: ContextMenuIcon::None,
        label: "Copy Relative Path".to_owned(),
        shortcut: if macos { Some("⇧⌘C") } else { None },
        enabled: !rel_path.as_os_str().is_empty(),
        action: ContextMenuAction::CopyRelativePath(rel_path.clone()),
    });

    let reveal_label = if macos {
        "Reveal in Finder"
    } else if windows {
        "Reveal in Explorer"
    } else {
        "Show in File Manager"
    };
    items.push(ContextMenuItem::Action {
        id: "project-reveal",
        icon: ContextMenuIcon::None,
        label: reveal_label.to_owned(),
        shortcut: None,
        enabled: true,
        action: ContextMenuAction::ProjectRevealInFinder(rel_path.clone()),
    });
    if !is_dir {
        items.push(ContextMenuItem::Action {
            id: "project-open-external",
            icon: ContextMenuIcon::None,
            label: "Open in External App".to_owned(),
            shortcut: if macos { Some("⌥⌘F4") } else { None },
            enabled: true,
            action: ContextMenuAction::OpenInExternalApp(rel_path),
        });
    }

    items
}

/// Builds the deterministic item list for a *Database* explorer right-click context menu (`KOVA-067`).
#[must_use]
#[allow(
    clippy::too_many_lines,
    reason = "covers each DbNodeKey variant cleanly in one self-contained menu builder"
)]
pub(super) fn build_database_context_menu(
    node: &DbNodeKey,
    status: Option<&ConnectionStatus>,
    copy_text: Option<String>,
    macos: bool,
) -> Vec<ContextMenuItem> {
    let (sc_ddl, sc_console, sc_copy, sc_refresh) = if macos {
        ("⌘⌥G", "⇧⌘F10", "⌘C", "⌘R")
    } else {
        ("Ctrl+Alt+G", "Ctrl+Shift+F10", "Ctrl+C", "F5")
    };
    let mut items = Vec::new();

    match node {
        DbNodeKey::Table(source_id, schema, name) | DbNodeKey::View(source_id, schema, name) => {
            let object_kind = if matches!(node, DbNodeKey::Table(..)) {
                DbObjectKind::Table
            } else {
                DbObjectKind::View
            };
            let schema_opt = (!schema.is_empty()).then(|| schema.clone());
            items.push(ContextMenuItem::Action {
                id: "db-jump-to-data",
                icon: ContextMenuIcon::Run,
                label: "Jump to Data".to_owned(),
                shortcut: Some("F4"),
                enabled: true,
                action: ContextMenuAction::DbJumpToData {
                    source_id: source_id.clone(),
                    schema: schema_opt.clone(),
                    table: name.clone(),
                },
            });
            items.push(ContextMenuItem::Action {
                id: "db-generate-ddl",
                icon: ContextMenuIcon::None,
                label: "Generate DDL".to_owned(),
                shortcut: Some(sc_ddl),
                enabled: true,
                action: ContextMenuAction::DbGenerateDdl {
                    source_id: source_id.clone(),
                    object_kind,
                    schema: schema_opt.clone(),
                    name: name.clone(),
                },
            });
            items.push(ContextMenuItem::Action {
                id: "db-send-ddl-to-agent",
                icon: ContextMenuIcon::None,
                label: "Send DDL to Agent".to_owned(),
                shortcut: None,
                enabled: true,
                action: ContextMenuAction::DbSendDdlToAgent {
                    source_id: source_id.clone(),
                    object_kind,
                    schema: schema_opt.clone(),
                    name: name.clone(),
                },
            });
            items.push(ContextMenuItem::Action {
                id: "db-open-console",
                icon: ContextMenuIcon::None,
                label: "Open Query Console".to_owned(),
                shortcut: Some(sc_console),
                enabled: true,
                action: ContextMenuAction::DbOpenQueryConsole {
                    source_id: source_id.clone(),
                    default_schema: schema_opt,
                },
            });
            items.push(ContextMenuItem::Separator);
            items.push(ContextMenuItem::Action {
                id: "db-copy-qualified",
                icon: ContextMenuIcon::None,
                label: "Copy Qualified Name".to_owned(),
                shortcut: Some(sc_copy),
                enabled: copy_text.is_some(),
                action: ContextMenuAction::DbCopyQualifiedName(copy_text.unwrap_or_default()),
            });
            items.push(ContextMenuItem::Action {
                id: "db-refresh",
                icon: ContextMenuIcon::None,
                label: "Refresh".to_owned(),
                shortcut: Some(sc_refresh),
                enabled: true,
                action: ContextMenuAction::DbRefresh(node.clone()),
            });
        }
        DbNodeKey::DataSource(source_id) => {
            let is_connected = matches!(status, Some(ConnectionStatus::Connected { .. }));
            items.push(ContextMenuItem::Action {
                id: "db-open-console",
                icon: ContextMenuIcon::None,
                label: "Open Query Console".to_owned(),
                shortcut: Some(sc_console),
                enabled: true,
                action: ContextMenuAction::DbOpenQueryConsole {
                    source_id: source_id.clone(),
                    default_schema: None,
                },
            });
            items.push(ContextMenuItem::Action {
                id: "db-properties",
                icon: ContextMenuIcon::None,
                label: "Properties…".to_owned(),
                shortcut: None,
                enabled: true,
                action: ContextMenuAction::DbProperties(source_id.clone()),
            });
            if is_connected {
                items.push(ContextMenuItem::Action {
                    id: "db-disconnect",
                    icon: ContextMenuIcon::None,
                    label: "Disconnect".to_owned(),
                    shortcut: None,
                    enabled: true,
                    action: ContextMenuAction::DbDisconnect(source_id.clone()),
                });
            } else {
                items.push(ContextMenuItem::Action {
                    id: "db-connect",
                    icon: ContextMenuIcon::Run,
                    label: "Connect".to_owned(),
                    shortcut: None,
                    enabled: true,
                    action: ContextMenuAction::DbConnect(source_id.clone()),
                });
            }
            items.push(ContextMenuItem::Separator);
            items.push(ContextMenuItem::Action {
                id: "db-refresh",
                icon: ContextMenuIcon::None,
                label: "Refresh".to_owned(),
                shortcut: Some(sc_refresh),
                enabled: true,
                action: ContextMenuAction::DbRefresh(node.clone()),
            });
            items.push(ContextMenuItem::Action {
                id: "db-duplicate",
                icon: ContextMenuIcon::None,
                label: "Duplicate Data Source".to_owned(),
                shortcut: None,
                enabled: true,
                action: ContextMenuAction::DbDuplicateSource(source_id.clone()),
            });
            items.push(ContextMenuItem::Action {
                id: "db-remove",
                icon: ContextMenuIcon::None,
                label: "Remove Data Source".to_owned(),
                shortcut: None,
                enabled: true,
                action: ContextMenuAction::DbRemoveSource(source_id.clone()),
            });
        }
        DbNodeKey::Schema(source_id, schema) => {
            items.push(ContextMenuItem::Action {
                id: "db-send-ddl-to-agent",
                icon: ContextMenuIcon::None,
                label: "Send DDL to Agent".to_owned(),
                shortcut: None,
                enabled: true,
                action: ContextMenuAction::DbSendDdlToAgent {
                    source_id: source_id.clone(),
                    object_kind: DbObjectKind::Schema,
                    schema: Some(schema.clone()),
                    name: schema.clone(),
                },
            });
            items.push(ContextMenuItem::Action {
                id: "db-open-console",
                icon: ContextMenuIcon::None,
                label: "Open Query Console".to_owned(),
                shortcut: Some(sc_console),
                enabled: true,
                action: ContextMenuAction::DbOpenQueryConsole {
                    source_id: source_id.clone(),
                    default_schema: Some(schema.clone()),
                },
            });
            items.push(ContextMenuItem::Action {
                id: "db-refresh",
                icon: ContextMenuIcon::None,
                label: "Refresh".to_owned(),
                shortcut: Some(sc_refresh),
                enabled: true,
                action: ContextMenuAction::DbRefresh(node.clone()),
            });
        }
        DbNodeKey::Column(..) => {
            items.push(ContextMenuItem::Action {
                id: "db-copy-name",
                icon: ContextMenuIcon::None,
                label: "Copy Name".to_owned(),
                shortcut: Some(sc_copy),
                enabled: copy_text.is_some(),
                action: ContextMenuAction::DbCopyQualifiedName(copy_text.unwrap_or_default()),
            });
            items.push(ContextMenuItem::Action {
                id: "db-refresh",
                icon: ContextMenuIcon::None,
                label: "Refresh".to_owned(),
                shortcut: Some(sc_refresh),
                enabled: true,
                action: ContextMenuAction::DbRefresh(node.clone()),
            });
        }
        DbNodeKey::Index(source_id, schema, name)
        | DbNodeKey::Sequence(source_id, schema, name)
        | DbNodeKey::Function(source_id, schema, name) => {
            let object_kind = match node {
                DbNodeKey::Index(..) => DbObjectKind::Index,
                DbNodeKey::Sequence(..) => DbObjectKind::Sequence,
                _ => DbObjectKind::Function,
            };
            items.push(ContextMenuItem::Action {
                id: "db-copy-name",
                icon: ContextMenuIcon::None,
                label: "Copy Name".to_owned(),
                shortcut: Some(sc_copy),
                enabled: copy_text.is_some(),
                action: ContextMenuAction::DbCopyQualifiedName(copy_text.unwrap_or_default()),
            });
            items.push(ContextMenuItem::Action {
                id: "db-generate-ddl",
                icon: ContextMenuIcon::None,
                label: "Generate DDL".to_owned(),
                shortcut: Some(sc_ddl),
                enabled: true,
                action: ContextMenuAction::DbGenerateDdl {
                    source_id: source_id.clone(),
                    object_kind,
                    schema: (!schema.is_empty()).then(|| schema.clone()),
                    name: name.clone(),
                },
            });
            items.push(ContextMenuItem::Action {
                id: "db-send-ddl-to-agent",
                icon: ContextMenuIcon::None,
                label: "Send DDL to Agent".to_owned(),
                shortcut: None,
                enabled: true,
                action: ContextMenuAction::DbSendDdlToAgent {
                    source_id: source_id.clone(),
                    object_kind,
                    schema: (!schema.is_empty()).then(|| schema.clone()),
                    name: name.clone(),
                },
            });
            items.push(ContextMenuItem::Action {
                id: "db-refresh",
                icon: ContextMenuIcon::None,
                label: "Refresh".to_owned(),
                shortcut: Some(sc_refresh),
                enabled: true,
                action: ContextMenuAction::DbRefresh(node.clone()),
            });
        }
        DbNodeKey::Category(..) | DbNodeKey::Placeholder(..) => {
            items.push(ContextMenuItem::Action {
                id: "db-refresh",
                icon: ContextMenuIcon::None,
                label: "Refresh".to_owned(),
                shortcut: Some(sc_refresh),
                enabled: true,
                action: ContextMenuAction::DbRefresh(node.clone()),
            });
        }
    }

    items
}

/// Input parameters for building a SQL `Database Results` data grid right-click menu (`KOVA-069`).
#[derive(Debug, Clone)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent enabled-state flags captured once when the grid context menu opens"
)]
pub(super) struct GridContextMenuInput {
    /// Clicked visual row index.
    pub(super) vis_row: usize,
    /// Clicked column index.
    pub(super) col_idx: usize,
    /// Name of the clicked column.
    pub(super) column_name: String,
    /// Compact text value of the clicked cell (used for `Filter by Value`).
    pub(super) cell_display: String,
    /// Whether the result set is editable.
    pub(super) editable: bool,
    /// Whether the clicked column allows `NULL`.
    pub(super) nullable: bool,
    /// Whether the clicked cell is a binary `BLOB`.
    pub(super) is_blob: bool,
    /// Whether the clicked cell currently has an uncommitted edit.
    pub(super) is_dirty: bool,
    /// Whether the platform uses macOS shortcut glyphs (`⌘`, `⌫`).
    pub(super) macos: bool,
}

/// Builds the deterministic item list for a SQL data grid cell right-click menu (`FR-6`).
#[must_use]
#[allow(
    clippy::too_many_lines,
    reason = "flat declarative menu layout matching FR-6 items 1..14"
)]
pub(super) fn build_grid_context_menu(input: GridContextMenuInput) -> Vec<ContextMenuItem> {
    let (sc_copy, sc_null) = if input.macos {
        ("⌘C", "⌘⌫")
    } else {
        ("Ctrl+C", "Del")
    };
    let mut items = vec![
        ContextMenuItem::Action {
            id: "db-grid-inspect",
            icon: ContextMenuIcon::None,
            label: "Inspect Value".to_owned(),
            shortcut: Some("Space"),
            enabled: true,
            action: ContextMenuAction::DbGridInspect {
                vis_row: input.vis_row,
                col_idx: input.col_idx,
            },
        },
        ContextMenuItem::Action {
            id: "db-grid-edit",
            icon: ContextMenuIcon::None,
            label: "Edit Cell".to_owned(),
            shortcut: Some("F2"),
            enabled: input.editable && !input.is_blob,
            action: ContextMenuAction::DbGridEditCell {
                vis_row: input.vis_row,
                col_idx: input.col_idx,
            },
        },
        ContextMenuItem::Action {
            id: "db-grid-set-null",
            icon: ContextMenuIcon::None,
            label: "Set NULL".to_owned(),
            shortcut: Some(sc_null),
            enabled: input.editable && input.nullable,
            action: ContextMenuAction::DbGridSetNull {
                vis_row: input.vis_row,
                col_idx: input.col_idx,
            },
        },
        ContextMenuItem::Separator,
        ContextMenuItem::Action {
            id: "db-grid-copy-cell",
            icon: ContextMenuIcon::None,
            label: "Copy Cell".to_owned(),
            shortcut: Some(sc_copy),
            enabled: true,
            action: ContextMenuAction::DbGridCopyCell {
                vis_row: input.vis_row,
                col_idx: input.col_idx,
            },
        },
        ContextMenuItem::Action {
            id: "db-grid-copy-tsv",
            icon: ContextMenuIcon::None,
            label: "Copy Row(s) as TSV".to_owned(),
            shortcut: None,
            enabled: true,
            action: ContextMenuAction::DbGridCopyFormat { format: None },
        },
        ContextMenuItem::Action {
            id: "db-grid-copy-csv",
            icon: ContextMenuIcon::None,
            label: "Copy Row(s) as CSV".to_owned(),
            shortcut: None,
            enabled: true,
            action: ContextMenuAction::DbGridCopyFormat {
                format: Some(ExportFormat::Csv),
            },
        },
        ContextMenuItem::Action {
            id: "db-grid-copy-json",
            icon: ContextMenuIcon::None,
            label: "Copy Row(s) as JSON".to_owned(),
            shortcut: None,
            enabled: true,
            action: ContextMenuAction::DbGridCopyFormat {
                format: Some(ExportFormat::Json),
            },
        },
        ContextMenuItem::Action {
            id: "db-grid-copy-sql",
            icon: ContextMenuIcon::None,
            label: "Copy Row(s) as SQL INSERT".to_owned(),
            shortcut: None,
            enabled: true,
            action: ContextMenuAction::DbGridCopyFormat {
                format: Some(ExportFormat::SqlInsert),
            },
        },
        ContextMenuItem::Action {
            id: "db-grid-copy-md",
            icon: ContextMenuIcon::None,
            label: "Copy Row(s) as Markdown".to_owned(),
            shortcut: None,
            enabled: true,
            action: ContextMenuAction::DbGridCopyFormat {
                format: Some(ExportFormat::Markdown),
            },
        },
        ContextMenuItem::Action {
            id: "db-grid-copy-col",
            icon: ContextMenuIcon::None,
            label: format!(
                "Copy Column Name ({})",
                truncate_menu_label(&input.column_name, 20)
            ),
            shortcut: None,
            enabled: true,
            action: ContextMenuAction::DbGridCopyColumnName(input.column_name.clone()),
        },
        ContextMenuItem::Separator,
        ContextMenuItem::Action {
            id: "db-grid-filter-val",
            icon: ContextMenuIcon::None,
            label: "Filter by Value".to_owned(),
            shortcut: None,
            enabled: true,
            action: ContextMenuAction::DbGridFilterByValue {
                column_name: input.column_name,
                value_text: input.cell_display,
            },
        },
        ContextMenuItem::Action {
            id: "db-grid-add-row",
            icon: ContextMenuIcon::None,
            label: "Add Row".to_owned(),
            shortcut: None,
            enabled: input.editable,
            action: ContextMenuAction::DbGridAddRow,
        },
        ContextMenuItem::Action {
            id: "db-grid-del-rows",
            icon: ContextMenuIcon::None,
            label: "Delete Selected Row(s)".to_owned(),
            shortcut: None,
            enabled: input.editable,
            action: ContextMenuAction::DbGridDeleteRows,
        },
    ];
    if input.is_dirty {
        items.push(ContextMenuItem::Action {
            id: "db-grid-revert-cell",
            icon: ContextMenuIcon::None,
            label: "Revert Cell Change".to_owned(),
            shortcut: None,
            enabled: true,
            action: ContextMenuAction::DbGridRevertCell {
                vis_row: input.vis_row,
                col_idx: input.col_idx,
            },
        });
    }
    items
}

/// Outcome of feeding a keystroke into [`ContextMenuModel::handle_key`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ContextMenuKeyOutcome {
    /// Menu selection changed (caller should re-render).
    Consumed,
    /// User pressed `Enter` on an enabled item.
    Activate,
    /// User pressed `Escape` to dismiss the menu.
    Close,
    /// Key is ignored (not consumed by the context menu).
    Ignored,
}

/// Headless state model for the floating context menu.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct ContextMenuModel {
    items: Vec<ContextMenuItem>,
    selected_index: Option<usize>,
    anchor_px: (f32, f32),
}

impl ContextMenuModel {
    /// Creates a new [`ContextMenuModel`] anchored at `anchor_px`.
    #[must_use]
    pub(super) const fn new(anchor_px: (f32, f32), items: Vec<ContextMenuItem>) -> Self {
        Self {
            items,
            selected_index: None,
            anchor_px,
        }
    }

    /// Returns the items rendered in the menu.
    #[must_use]
    pub(super) fn items(&self) -> &[ContextMenuItem] {
        &self.items
    }

    /// Returns the currently highlighted row index (if navigated by keyboard).
    #[must_use]
    pub(super) const fn selected_index(&self) -> Option<usize> {
        self.selected_index
    }

    /// Returns the raw window-space anchor `(x, y)` in logical pixels.
    #[must_use]
    pub(super) const fn anchor_px(&self) -> (f32, f32) {
        self.anchor_px
    }

    /// Estimates the rendered height of the menu in logical pixels for viewport clamping.
    #[must_use]
    pub(super) fn estimated_height(&self) -> f32 {
        let rows_h: f32 = self
            .items
            .iter()
            .map(|item| match item {
                ContextMenuItem::Action { .. } => CONTEXT_MENU_ROW_HEIGHT_PX,
                ContextMenuItem::Separator => CONTEXT_MENU_SEPARATOR_HEIGHT_PX,
            })
            .sum();
        rows_h + CONTEXT_MENU_PADDING_PX * 2.0 + 2.0
    }

    /// Moves keyboard highlight by `delta` (`+1` or `-1`), skipping separators and disabled items.
    pub(super) fn move_selection(&mut self, delta: isize) {
        let enabled_indices: Vec<usize> = self
            .items
            .iter()
            .enumerate()
            .filter_map(|(idx, item)| item.is_enabled_action().then_some(idx))
            .collect();
        if enabled_indices.is_empty() {
            self.selected_index = None;
            return;
        }
        let next_pos = match self
            .selected_index
            .and_then(|cur| enabled_indices.iter().position(|&idx| idx == cur))
        {
            Some(pos) => {
                let len = enabled_indices.len();
                let step = delta.unsigned_abs() % len;
                if delta >= 0 {
                    (pos + step) % len
                } else {
                    (pos + len - step) % len
                }
            }
            None => {
                if delta >= 0 {
                    0
                } else {
                    enabled_indices.len() - 1
                }
            }
        };
        self.selected_index = Some(enabled_indices[next_pos]);
    }

    /// Returns the action of the highlighted row when it is enabled.
    #[must_use]
    pub(super) fn selected_action(&self) -> Option<&ContextMenuAction> {
        let idx = self.selected_index?;
        match self.items.get(idx)? {
            ContextMenuItem::Action {
                enabled: true,
                action,
                ..
            } => Some(action),
            _ => None,
        }
    }

    /// Handles a keystroke while the context menu is open.
    pub(super) fn handle_key(&mut self, keystroke: &Keystroke) -> ContextMenuKeyOutcome {
        let mods = &keystroke.modifiers;
        if mods.platform || mods.control || mods.alt {
            return ContextMenuKeyOutcome::Ignored;
        }
        match keystroke.key.as_str() {
            "escape" => ContextMenuKeyOutcome::Close,
            "down" => {
                self.move_selection(1);
                ContextMenuKeyOutcome::Consumed
            }
            "up" => {
                self.move_selection(-1);
                ContextMenuKeyOutcome::Consumed
            }
            "enter" => {
                if self.selected_action().is_some() {
                    ContextMenuKeyOutcome::Activate
                } else {
                    ContextMenuKeyOutcome::Close
                }
            }
            _ => ContextMenuKeyOutcome::Ignored,
        }
    }
}

/// Active context menu wrapper storing the headless model and painted bounds.
#[derive(Debug, Clone)]
pub(super) struct ContextMenuState {
    model: ContextMenuModel,
    bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    submenu: Option<ContextMenuModel>,
    submenu_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
}

impl ContextMenuState {
    fn new(model: ContextMenuModel) -> Self {
        Self {
            model,
            bounds: Rc::new(Cell::new(None)),
            submenu: None,
            submenu_bounds: Rc::new(Cell::new(None)),
        }
    }
}

impl WorkspaceShell {
    /// Opens the editor right-click context menu at `position` for `(row, byte)`.
    #[allow(
        clippy::too_many_lines,
        reason = "assembles editor navigation, refactoring, path copy, Local History, and Git entries"
    )]
    pub(super) fn open_editor_context_menu(
        &mut self,
        position: Point<Pixels>,
        row: usize,
        byte: usize,
        cx: &mut Context<'_, Self>,
    ) {
        self.close_completion_popup(cx);
        self.close_hover_doc(cx);
        self.close_project_options(cx);

        let Some(editor) = self.active_editor().cloned() else {
            return;
        };
        let can_paste = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .is_some_and(|text| !text.is_empty());

        let read_only = editor.read(cx).is_read_only();
        let macos = cfg!(target_os = "macos");
        let mut items = {
            let ed = editor.read(cx);
            let enclosing = ed
                .syntax()
                .map_or_else(Default::default, |syn| syn.enclosing_entry_points_at(row));
            build_editor_context_menu(EditorContextMenuInput {
                enclosing,
                clicked_byte: byte,
                can_go_to_definition: ed.can_go_to_definition_at(byte),
                read_only,
                can_paste,
                macos,
            })
        };
        items.push(ContextMenuItem::Separator);
        items.push(ContextMenuItem::Action {
            id: "find-usages",
            icon: ContextMenuIcon::None,
            label: "Find Usages".to_owned(),
            shortcut: Some(if macos { "⌥F7" } else { "Alt+F7" }),
            enabled: true,
            action: ContextMenuAction::EditorFindUsages(byte),
        });
        items.push(ContextMenuItem::Action {
            id: "refactor-this",
            icon: ContextMenuIcon::None,
            label: "Refactor...".to_owned(),
            shortcut: Some(if macos { "⌃T" } else { "Ctrl+Alt+Shift+T" }),
            enabled: !read_only,
            action: ContextMenuAction::EditorRefactor,
        });
        if let Some(key) = self.active_document_key() {
            items.push(ContextMenuItem::Separator);
            items.push(ContextMenuItem::Action {
                id: "editor-copy-rel-path",
                icon: ContextMenuIcon::None,
                label: "Copy Relative Path".to_owned(),
                shortcut: if macos { Some("⇧⌘C") } else { None },
                enabled: true,
                action: ContextMenuAction::CopyRelativePath(key.clone()),
            });
            items.push(ContextMenuItem::Action {
                id: "editor-copy-path-line",
                icon: ContextMenuIcon::None,
                label: format!("Copy Path:Line ({})", row.saturating_add(1)),
                shortcut: None,
                enabled: true,
                action: ContextMenuAction::CopyPathWithLine(key.clone(), row.saturating_add(1)),
            });
            items.push(ContextMenuItem::Action {
                id: "editor-open-external",
                icon: ContextMenuIcon::None,
                label: "Open in External App".to_owned(),
                shortcut: if macos { Some("⌥⌘F4") } else { None },
                enabled: self.disk_path_for_key(&key).is_some(),
                action: ContextMenuAction::OpenInExternalApp(key.clone()),
            });
        }
        items.push(ContextMenuItem::Separator);
        items.push(ContextMenuItem::Action {
            id: "local-history-save",
            icon: ContextMenuIcon::None,
            label: "Local History: Save Checkpoint".to_owned(),
            shortcut: None,
            enabled: self.project.root().is_some(),
            action: ContextMenuAction::LocalHistorySaveCheckpoint,
        });
        items.push(ContextMenuItem::Action {
            id: "local-history-restore",
            icon: ContextMenuIcon::None,
            label: "Local History: Restore Latest".to_owned(),
            shortcut: None,
            enabled: self.project.root().is_some(),
            action: ContextMenuAction::LocalHistoryRestoreLatest,
        });
        if let (Some(repo), Some(key)) = (self.git_repo.as_ref(), self.active_document_key()) {
            let path = self
                .disk_path_for_key(&key)
                .and_then(|disk| repo.relative_path(disk).ok());
            if let Some(path) = path {
                let selection = editor.read(cx).primary_selection_text();
                items.push(ContextMenuItem::Separator);
                items.push(git_parent_item(GitContextTarget {
                    path: Some(path),
                    selection,
                }));
            }
        }
        self.context_menu = Some(ContextMenuState::new(ContextMenuModel::new(
            (f32::from(position.x), f32::from(position.y)),
            items,
        )));
        cx.notify();
    }

    /// Opens the right-click context menu for an open image preview tab (`Zoom`, `Chessboard`,
    /// `Copy Path`, `Reveal in Finder`, `Open in External App`, and `Git ›`).
    #[allow(
        clippy::too_many_lines,
        reason = "builds complete image viewer context menu with zoom, backdrop, file, and Git entries"
    )]
    pub(super) fn open_image_context_menu(
        &mut self,
        pane_id: crate::dock::PaneId,
        tab_id: crate::dock::TabId,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.close_completion_popup(cx);
        self.close_hover_doc(cx);
        self.close_project_options(cx);
        self.set_active_pane(pane_id, cx);
        self.focus_active_editor(window, cx);

        let Some((rel_path, abs_path, zoom, show_chessboard)) =
            self.panes.get(&pane_id).and_then(|pane| {
                let img_state = pane.image_views.get(&tab_id)?;
                let rel = pane
                    .tabs
                    .tabs()
                    .iter()
                    .find(|t| t.id == tab_id)
                    .and_then(|t| t.path.clone())
                    .unwrap_or_else(|| img_state.abs_path.clone());
                Some((
                    rel,
                    img_state.abs_path.clone(),
                    img_state.zoom,
                    img_state.show_chessboard,
                ))
            })
        else {
            return;
        };

        let macos = cfg!(target_os = "macos");
        let mut items = vec![
            ContextMenuItem::Action {
                id: "image-zoom-in",
                icon: ContextMenuIcon::None,
                label: "Zoom In".to_owned(),
                shortcut: if macos { Some("⌘+") } else { Some("Ctrl++") },
                enabled: true,
                action: ContextMenuAction::ImageZoom {
                    pane_id,
                    tab_id,
                    mode: zoom.zoom_in(),
                },
            },
            ContextMenuItem::Action {
                id: "image-zoom-out",
                icon: ContextMenuIcon::None,
                label: "Zoom Out".to_owned(),
                shortcut: if macos { Some("⌘-") } else { Some("Ctrl+-") },
                enabled: true,
                action: ContextMenuAction::ImageZoom {
                    pane_id,
                    tab_id,
                    mode: zoom.zoom_out(),
                },
            },
            ContextMenuItem::Action {
                id: "image-actual-size",
                icon: ContextMenuIcon::None,
                label: "1:1 Actual Size".to_owned(),
                shortcut: None,
                enabled: zoom != super::image_viewer::ImageZoomMode::Percent(100),
                action: ContextMenuAction::ImageZoom {
                    pane_id,
                    tab_id,
                    mode: super::image_viewer::ImageZoomMode::Percent(100),
                },
            },
            ContextMenuItem::Action {
                id: "image-fit-window",
                icon: ContextMenuIcon::None,
                label: "Fit Zoom to Window".to_owned(),
                shortcut: None,
                enabled: zoom != super::image_viewer::ImageZoomMode::Fit,
                action: ContextMenuAction::ImageZoom {
                    pane_id,
                    tab_id,
                    mode: super::image_viewer::ImageZoomMode::Fit,
                },
            },
            ContextMenuItem::Separator,
            ContextMenuItem::Action {
                id: "image-toggle-chessboard",
                icon: ContextMenuIcon::None,
                label: if show_chessboard {
                    "Hide Chessboard".to_owned()
                } else {
                    "Show Chessboard".to_owned()
                },
                shortcut: None,
                enabled: true,
                action: ContextMenuAction::ImageToggleChessboard { pane_id, tab_id },
            },
            ContextMenuItem::Separator,
            ContextMenuItem::Action {
                id: "image-copy-path",
                icon: ContextMenuIcon::None,
                label: "Copy Path".to_owned(),
                shortcut: None,
                enabled: true,
                action: ContextMenuAction::ProjectCopyPath(rel_path.clone()),
            },
            ContextMenuItem::Action {
                id: "image-copy-rel-path",
                icon: ContextMenuIcon::None,
                label: "Copy Relative Path".to_owned(),
                shortcut: if macos { Some("⇧⌘C") } else { None },
                enabled: true,
                action: ContextMenuAction::CopyRelativePath(rel_path.clone()),
            },
            ContextMenuItem::Action {
                id: "image-reveal",
                icon: ContextMenuIcon::None,
                label: if macos {
                    "Reveal in Finder".to_owned()
                } else {
                    "Show in File Manager".to_owned()
                },
                shortcut: None,
                enabled: true,
                action: ContextMenuAction::ProjectRevealInFinder(rel_path.clone()),
            },
            ContextMenuItem::Action {
                id: "image-open-external",
                icon: ContextMenuIcon::None,
                label: "Open in External App".to_owned(),
                shortcut: if macos { Some("⌥⌘F4") } else { None },
                enabled: true,
                action: ContextMenuAction::OpenInExternalApp(rel_path),
            },
        ];

        if let Some(repo) = self.git_repo.as_ref()
            && let Ok(git_rel) = repo.relative_path(&abs_path)
        {
            items.push(ContextMenuItem::Separator);
            items.push(git_parent_item(GitContextTarget {
                path: Some(git_rel),
                selection: None,
            }));
        }

        self.context_menu = Some(ContextMenuState::new(ContextMenuModel::new(
            (f32::from(position.x), f32::from(position.y)),
            items,
        )));
        cx.notify();
    }

    /// Opens the *Database* explorer right-click context menu for visible `row` at `position` (`KOVA-067`).
    pub(crate) fn open_database_context_menu(
        &mut self,
        row: usize,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.close_completion_popup(cx);
        self.close_project_options(cx);
        self.db_explorer.set_filter_active(false);
        self.db_explorer.select_index(row);
        self.dock_layout.focus(FocusedRegion::StructureDock);
        window.focus(&self.focus_handle);

        let Some(entry) = self.db_explorer.visible_rows().get(row).cloned() else {
            return;
        };
        let status = self.db_explorer.source_status(entry.key.source_id());
        let copy_text = self.db_explorer.copy_name_for_key(&entry.key);
        let items =
            build_database_context_menu(&entry.key, status, copy_text, cfg!(target_os = "macos"));
        self.context_menu = Some(ContextMenuState::new(ContextMenuModel::new(
            (f32::from(position.x), f32::from(position.y)),
            items,
        )));
        cx.notify();
    }

    /// Opens the *Project* tree right-click context menu for visible `row` at `position`.
    pub(super) fn open_project_context_menu(
        &mut self,
        row: usize,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.close_completion_popup(cx);
        self.close_hover_doc(cx);
        self.close_project_options(cx);
        self.project_tree.select_index(row);
        self.dock_layout.focus(FocusedRegion::ProjectDock);
        window.focus(&self.focus_handle);

        let Some(node) = self.project_tree.visible_row(row).cloned() else {
            return;
        };
        let is_dir = node.is_dir();
        let is_test = if is_dir {
            self.project_tree.is_test_directory(&node.path)
        } else {
            is_test_file_path(&node.path) || self.open_syntax_has_tests(&node.path, cx)
        };
        let rel_path = node.path.clone();
        let mut items = build_project_tree_context_menu(
            node.path,
            &node.name,
            is_dir,
            is_test,
            cfg!(target_os = "macos"),
            cfg!(target_os = "windows"),
        );
        if self.project.root().is_some() {
            items.push(ContextMenuItem::Separator);
            items.push(ContextMenuItem::Action {
                id: "project-local-history-save",
                icon: ContextMenuIcon::None,
                label: "Local History: Save Checkpoint".to_owned(),
                shortcut: None,
                enabled: true,
                action: ContextMenuAction::LocalHistorySaveCheckpoint,
            });
            items.push(ContextMenuItem::Action {
                id: "project-local-history-restore",
                icon: ContextMenuIcon::None,
                label: "Local History: Restore Latest".to_owned(),
                shortcut: None,
                enabled: true,
                action: ContextMenuAction::LocalHistoryRestoreLatest,
            });
        }
        if let (Some(repo), Some(root)) = (self.git_repo.as_ref(), self.project.root()) {
            let path = repo.relative_path(root.join(rel_path)).ok();
            items.push(ContextMenuItem::Separator);
            items.push(git_parent_item(GitContextTarget {
                path,
                selection: None,
            }));
        }
        self.context_menu = Some(ContextMenuState::new(ContextMenuModel::new(
            (f32::from(position.x), f32::from(position.y)),
            items,
        )));
        cx.notify();
    }

    /// Opens the SQL `Database Results` grid cell context menu at `position`.
    pub(super) fn open_db_grid_context_menu(
        &mut self,
        vis_row: usize,
        col_idx: usize,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.close_completion_popup(cx);
        self.close_project_options(cx);
        self.db_export_menu_open = false;
        self.dock_layout.focus(FocusedRegion::BottomPanel);
        window.focus(&self.focus_handle);

        let Some(grid) = self.db_results.active_grid_mut() else {
            return;
        };
        if !grid.selection.is_selected(vis_row, col_idx) {
            grid.selection.select_cell(vis_row, col_idx, false);
        }
        let Some(&row_ref) = grid.visible_rows.get(vis_row) else {
            return;
        };
        let Some(col) = grid.page.columns.get(col_idx) else {
            return;
        };
        let val = grid.cell_value(row_ref, col_idx);
        let items = build_grid_context_menu(GridContextMenuInput {
            vis_row,
            col_idx,
            column_name: col.name.clone(),
            cell_display: val.display_compact(),
            editable: grid.is_editable() && !grid.pending.is_row_deleted(row_ref),
            nullable: col.nullable,
            is_blob: matches!(val, crate::database::DbValue::Bytes(_)),
            is_dirty: grid.pending.is_cell_dirty(row_ref, col_idx),
            macos: cfg!(target_os = "macos"),
        });
        self.context_menu = Some(ContextMenuState::new(ContextMenuModel::new(
            (f32::from(position.x), f32::from(position.y)),
            items,
        )));
        cx.notify();
    }

    fn open_git_submenu(&mut self, target: &GitContextTarget, cx: &mut Context<'_, Self>) {
        let Some(state) = self.context_menu.as_mut() else {
            return;
        };
        let parent_height = state.model.estimated_height();
        let (x, y) = compute_context_menu_origin(
            state.model.anchor_px(),
            CONTEXT_MENU_WIDTH_PX,
            parent_height,
            self.viewport_px,
        );
        let index = state
            .model
            .items()
            .iter()
            .position(|item| {
                matches!(
                    item,
                    ContextMenuItem::Action {
                        action: ContextMenuAction::OpenGitSubmenu(_),
                        ..
                    }
                )
            })
            .unwrap_or(0);
        let preceding: f32 = state.model.items()[..index]
            .iter()
            .map(|item| match item {
                ContextMenuItem::Action { .. } => CONTEXT_MENU_ROW_HEIGHT_PX,
                ContextMenuItem::Separator => CONTEXT_MENU_SEPARATOR_HEIGHT_PX,
            })
            .sum();
        let items = build_git_submenu(target, cfg!(target_os = "macos"));
        let submenu_height = ContextMenuModel::new((0.0, 0.0), items.clone()).estimated_height();
        let available_right = self.viewport_px.0 - x - CONTEXT_MENU_WIDTH_PX;
        let submenu_x = if available_right >= CONTEXT_MENU_WIDTH_PX + CONTEXT_MENU_EDGE_MARGIN_PX {
            x + CONTEXT_MENU_WIDTH_PX - 2.0
        } else {
            (x - CONTEXT_MENU_WIDTH_PX + 2.0).max(CONTEXT_MENU_EDGE_MARGIN_PX)
        };
        let submenu_y = (y + CONTEXT_MENU_PADDING_PX + preceding).min(
            (self.viewport_px.1 - submenu_height - CONTEXT_MENU_EDGE_MARGIN_PX)
                .max(CONTEXT_MENU_EDGE_MARGIN_PX),
        );
        state.submenu = Some(ContextMenuModel::new((submenu_x, submenu_y), items));
        cx.notify();
    }

    fn open_git_prompt(
        &mut self,
        command: GitContextCommand,
        target: GitContextTarget,
        cx: &mut Context<'_, Self>,
    ) {
        self.git_context_prompt = Some(GitPromptState {
            command,
            target,
            input: TextInputState::default(),
        });
        cx.notify();
    }

    pub(super) fn handle_git_prompt_key(
        &mut self,
        keystroke: &Keystroke,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        let Some(prompt) = self.git_context_prompt.as_mut() else {
            return false;
        };
        let mods = keystroke.modifiers;
        if !mods.platform && !mods.control && !mods.alt && keystroke.key == "escape" {
            self.git_context_prompt = None;
            cx.stop_propagation();
            cx.notify();
            return true;
        }
        if !mods.platform && !mods.control && !mods.alt && keystroke.key == "enter" {
            self.submit_git_prompt(window, cx);
            cx.stop_propagation();
            return true;
        }
        if (mods.platform || mods.control) && !mods.alt && keystroke.key == "a" {
            prompt.input.select_all();
        } else if (mods.platform || mods.control) && !mods.alt && keystroke.key == "v" {
            if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                prompt.input.paste(&text);
            }
        } else if !mods.platform && !mods.control {
            if let Some(text) = keystroke.key_char.as_deref() {
                prompt.input.insert(text);
            } else {
                prompt.input.handle_named_key(&keystroke.key);
            }
        }
        cx.stop_propagation();
        cx.notify();
        true
    }

    fn submit_git_prompt(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let Some(prompt) = self.git_context_prompt.take() else {
            return;
        };
        let value = prompt.input.text().trim().to_owned();
        self.execute_git_context_with_input(prompt.command, prompt.target, value, window, cx);
    }

    pub(super) fn render_git_prompt_overlay(
        &self,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Option<Stateful<Div>> {
        let prompt = self.git_context_prompt.as_ref()?;
        let theme = cx.global::<KovaTheme>();
        let (before, after) = prompt.input.split_at_cursor();
        let input = div()
            .h(px(32.0))
            .w_full()
            .px(px(8.0))
            .flex()
            .items_center()
            .bg(hsla_from_rgba(theme.surfaces().elevated))
            .border_1()
            .border_color(p.border_subtle)
            .child(before.to_owned())
            .child(div().w(px(2.0)).h(px(16.0)).bg(p.text_primary))
            .child(after.to_owned());
        let card = div()
            .w(px(400.0))
            .p(px(16.0))
            .flex()
            .flex_col()
            .gap(px(12.0))
            .rounded(px(12.0))
            .bg(hsla_from_rgba(theme.surfaces().elevated))
            .border_1()
            .border_color(p.border_strong())
            .shadow_lg()
            .child(
                div()
                    .text_size(px(13.5))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(p.text_primary)
                    .child(prompt.title()),
            )
            .child(input)
            .child(
                div()
                    .flex()
                    .justify_end()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .id("git-prompt-cancel")
                            .h(px(28.0))
                            .px(px(12.0))
                            .rounded(px(6.0))
                            .flex()
                            .items_center()
                            .text_size(px(12.0))
                            .text_color(p.text_secondary)
                            .cursor_pointer()
                            .hover(move |s| s.bg(p.hover).text_color(p.text_primary))
                            .child("Cancel")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.git_context_prompt = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("git-prompt-confirm")
                            .h(px(28.0))
                            .px(px(14.0))
                            .rounded(px(6.0))
                            .bg(p.tab_indicator)
                            .flex()
                            .items_center()
                            .text_size(px(12.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(hsla_from_rgba(theme.text().inverse))
                            .cursor_pointer()
                            .hover(|s| s.opacity(0.9))
                            .child("Confirm")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_git_prompt(window, cx);
                            })),
                    ),
            );
        Some(
            div()
                .id("git-context-prompt")
                .absolute()
                .inset_0()
                .bg(hsla_from_rgba(theme.surfaces().overlay))
                .flex()
                .items_center()
                .justify_center()
                .child(card),
        )
    }

    #[allow(
        clippy::too_many_lines,
        reason = "central match dispatching every GitContextCommand variant"
    )]
    fn execute_git_context_action(
        &mut self,
        command: GitContextCommand,
        target: GitContextTarget,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if self.git_repo.is_none() {
            self.set_notice(StatusKind::Warning, "No Git repository".to_owned(), cx);
            return;
        }
        match command {
            GitContextCommand::CommitFile => {
                if let Some(path) = target.path {
                    self.open_commit_panel(window, cx);
                    self.run_git_context_operation(
                        command,
                        GitContextOperation::Add(path),
                        window,
                        cx,
                    );
                }
            }
            GitContextCommand::Add => {
                if let Some(path) = target.path {
                    self.run_git_context_operation(
                        command,
                        GitContextOperation::Add(path),
                        window,
                        cx,
                    );
                }
            }
            GitContextCommand::Blame => {
                if let Some(path) = target.path {
                    self.open_path(Path::new(&path), None, window, cx);
                    if let Some(editor) = self.active_editor().cloned() {
                        editor.update(cx, |editor, cx| editor.set_inline_blame(true, cx));
                    }
                    self.set_notice(
                        StatusKind::Info,
                        format!("Git blame enabled for {path}"),
                        cx,
                    );
                }
            }
            GitContextCommand::ShowDiff => {
                if let Some(path) = target.path {
                    self.open_diff_view(DiffSource::LocalChanges { path }, window, cx);
                }
            }
            GitContextCommand::CompareRevision
            | GitContextCommand::CompareBranch
            | GitContextCommand::Merge
            | GitContextCommand::Rebase
            | GitContextCommand::NewTag
            | GitContextCommand::ResetHead
            | GitContextCommand::Stash
            | GitContextCommand::Rollback => {
                self.open_git_prompt(command, target, cx);
            }
            GitContextCommand::ShowHistory | GitContextCommand::ShowSelectionHistory => {
                if let Some(path) = target.path {
                    let selection = if command == GitContextCommand::ShowSelectionHistory {
                        target.selection
                    } else {
                        None
                    };
                    self.show_git_path_history(path, selection, window, cx);
                }
            }
            GitContextCommand::ShowCurrentRevision => {
                if let Some(path) = target.path {
                    self.open_diff_view(
                        DiffSource::Revision {
                            path,
                            revision: "HEAD".to_owned(),
                            label: "HEAD".to_owned(),
                        },
                        window,
                        cx,
                    );
                }
            }
            GitContextCommand::Push => {
                self.run_git_context_operation(command, GitContextOperation::Push, window, cx);
            }
            GitContextCommand::Pull | GitContextCommand::Fetch => {
                self.run_git_remote_operation(command, window, cx);
            }
            GitContextCommand::Branches => self.open_branches_popup(window, cx),
            GitContextCommand::NewBranch => {
                self.open_branches_popup(window, cx);
                if let Some((popup, _)) = &self.branches_popup {
                    popup.update(cx, crate::git::BranchesPopup::enter_new_branch);
                }
            }
            GitContextCommand::Unstash => {
                self.save_shadow_checkpoint("Pre-unstash", cx);
                self.run_git_context_operation(command, GitContextOperation::Unstash, window, cx);
            }
            GitContextCommand::OpenOnRemote => {
                self.open_git_target_on_remote(target.path, cx);
            }
            GitContextCommand::ShowRemotes => {
                self.show_git_remotes(cx);
            }
        }
    }

    #[allow(
        clippy::too_many_lines,
        reason = "central match handling user-entered Git prompt inputs across commands"
    )]
    fn execute_git_context_with_input(
        &mut self,
        command: GitContextCommand,
        target: GitContextTarget,
        value: String,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        match command {
            GitContextCommand::CompareRevision | GitContextCommand::CompareBranch => {
                if value.is_empty() {
                    self.set_notice(
                        StatusKind::Warning,
                        "Enter a revision, branch, or tag".to_owned(),
                        cx,
                    );
                    return;
                }
                if let Some(path) = target.path {
                    self.open_diff_view(
                        DiffSource::Revision {
                            path,
                            revision: value.clone(),
                            label: value,
                        },
                        window,
                        cx,
                    );
                }
            }
            GitContextCommand::Merge | GitContextCommand::Rebase => {
                if value.is_empty() {
                    self.set_notice(StatusKind::Warning, "Enter a branch or tag".to_owned(), cx);
                    return;
                }
                if !self.dirty_document_labels().is_empty() {
                    self.set_notice(
                        StatusKind::Warning,
                        "Save open files before changing branches".to_owned(),
                        cx,
                    );
                    return;
                }
                self.save_shadow_checkpoint("Pre-merge/rebase", cx);
                let operation = if command == GitContextCommand::Merge {
                    GitContextOperation::Merge(value)
                } else {
                    GitContextOperation::Rebase(value)
                };
                self.run_git_context_operation(command, operation, window, cx);
            }
            GitContextCommand::NewTag => {
                if value.is_empty() {
                    self.set_notice(StatusKind::Warning, "Enter a tag name".to_owned(), cx);
                    return;
                }
                self.run_git_context_operation(
                    command,
                    GitContextOperation::CreateTag(value),
                    window,
                    cx,
                );
            }
            GitContextCommand::ResetHead => {
                let Some((mode, revision)) = parse_reset_head_input(&value) else {
                    self.set_notice(
                        StatusKind::Warning,
                        "Enter a revision (e.g. HEAD~1, soft HEAD~1, mixed HEAD~1, hard HEAD~1)"
                            .to_owned(),
                        cx,
                    );
                    return;
                };
                if mode == GitResetMode::Hard {
                    self.save_shadow_checkpoint("Pre-reset-hard", cx);
                }
                self.run_git_context_operation(
                    command,
                    GitContextOperation::ResetHead { mode, revision },
                    window,
                    cx,
                );
            }
            GitContextCommand::Stash => self.run_git_context_operation(
                command,
                GitContextOperation::Stash(value),
                window,
                cx,
            ),
            GitContextCommand::Rollback => {
                if value != "ROLLBACK" {
                    self.set_notice(
                        StatusKind::Warning,
                        "Type ROLLBACK to discard changes".to_owned(),
                        cx,
                    );
                    return;
                }
                if let Some(path) = target.path {
                    if self.is_document_dirty(Path::new(&path)) {
                        self.set_notice(
                            StatusKind::Warning,
                            "Save the file before rollback".to_owned(),
                            cx,
                        );
                        return;
                    }
                    self.save_shadow_checkpoint(&format!("Pre-rollback {path}"), cx);
                    self.run_git_context_operation(
                        command,
                        GitContextOperation::Rollback(path),
                        window,
                        cx,
                    );
                }
            }
            _ => {}
        }
    }

    fn run_git_context_operation(
        &mut self,
        command: GitContextCommand,
        operation: GitContextOperation,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(repo) = self.git_repo.clone() else {
            return;
        };
        let check_repo = Arc::clone(&repo);
        self.set_notice(StatusKind::Info, format!("Running Git {command:?}…"), cx);
        cx.spawn_in(window, async move |this, cx| {
            let (result, head) = cx
                .background_executor()
                .spawn(async move {
                    let confirmed = matches!(
                        operation,
                        GitContextOperation::Rollback(_)
                            | GitContextOperation::Merge(_)
                            | GitContextOperation::Rebase(_)
                            | GitContextOperation::ResetHead { .. }
                            | GitContextOperation::Unstash
                    );
                    let result =
                        repo.run_context_operation_with_confirmation(&operation, confirmed);
                    let head = if result.is_ok() {
                        repo.head().ok()
                    } else {
                        None
                    };
                    (result, head)
                })
                .await;
            let _ignored = this.update_in(cx, |shell, window, cx| {
                if !shell
                    .git_repo
                    .as_ref()
                    .is_some_and(|active| Arc::ptr_eq(active, &check_repo))
                {
                    return;
                }
                match result {
                    Ok(output) => {
                        shell.after_git_write(window, cx);
                        if let Some(head) = head {
                            shell.status_bar.git_branch = Self::format_head_state(&head);
                        }
                        shell.set_notice(
                            StatusKind::Info,
                            if output.is_empty() {
                                format!("Git {command:?} complete")
                            } else {
                                output
                            },
                            cx,
                        );
                    }
                    Err(error) => shell.set_notice(StatusKind::Error, error.to_string(), cx),
                }
            });
        })
        .detach();
    }

    fn run_git_remote_operation(
        &mut self,
        command: GitContextCommand,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(repo) = self.git_repo.clone() else {
            return;
        };
        let check_repo = Arc::clone(&repo);
        self.set_notice(StatusKind::Info, format!("Running Git {command:?}…"), cx);
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    if command == GitContextCommand::Fetch {
                        repo.fetch().map(|summary| summary.message)
                    } else {
                        repo.pull().map(|summary| summary.message)
                    }
                })
                .await;
            let _ignored = this.update_in(cx, |shell, window, cx| {
                if !shell
                    .git_repo
                    .as_ref()
                    .is_some_and(|active| Arc::ptr_eq(active, &check_repo))
                {
                    return;
                }
                match result {
                    Ok(message) => {
                        shell.after_git_write(window, cx);
                        shell.set_notice(StatusKind::Info, message, cx);
                    }
                    Err(error) => shell.set_notice(StatusKind::Error, error.to_string(), cx),
                }
            });
        })
        .detach();
    }

    /// Closes the floating context menu if open.
    pub(crate) fn close_context_menu(&mut self, cx: &mut Context<'_, Self>) {
        if self.context_menu.take().is_some() {
            cx.notify();
        }
    }

    /// Capture-phase key handler for both context-menu levels.
    pub(super) fn handle_context_menu_key(
        &mut self,
        keystroke: &Keystroke,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        let Some(state) = self.context_menu.as_mut() else {
            return false;
        };
        let plain = !keystroke.modifiers.platform
            && !keystroke.modifiers.control
            && !keystroke.modifiers.alt;
        if let Some(submenu) = state.submenu.as_mut() {
            if plain && keystroke.key == "left" {
                state.submenu = None;
                cx.stop_propagation();
                cx.notify();
                return true;
            }
            let outcome = submenu.handle_key(keystroke);
            let action = submenu.selected_action().cloned();
            return self.finish_context_menu_key(outcome, action, window, cx);
        }
        if plain && keystroke.key == "right" {
            if let Some(ContextMenuAction::OpenGitSubmenu(target)) =
                state.model.selected_action().cloned()
            {
                self.open_git_submenu(&target, cx);
                cx.stop_propagation();
                return true;
            }
        }
        let outcome = state.model.handle_key(keystroke);
        let action = state.model.selected_action().cloned();
        if outcome == ContextMenuKeyOutcome::Activate {
            if let Some(ContextMenuAction::OpenGitSubmenu(target)) = action {
                self.open_git_submenu(&target, cx);
                cx.stop_propagation();
                return true;
            }
        }
        self.finish_context_menu_key(outcome, action, window, cx)
    }

    fn finish_context_menu_key(
        &mut self,
        outcome: ContextMenuKeyOutcome,
        action: Option<ContextMenuAction>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        match outcome {
            ContextMenuKeyOutcome::Close => self.close_context_menu(cx),
            ContextMenuKeyOutcome::Consumed => cx.notify(),
            ContextMenuKeyOutcome::Activate => {
                self.close_context_menu(cx);
                if let Some(action) = action {
                    self.execute_context_menu_action(action, window, cx);
                }
            }
            ContextMenuKeyOutcome::Ignored => return false,
        }
        cx.stop_propagation();
        true
    }

    /// Dismisses the floating context menu when a mouse down lands outside its bounds.
    pub(super) fn handle_context_menu_outside_click(
        &mut self,
        event: &MouseDownEvent,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(state) = self.context_menu.as_ref() else {
            return;
        };
        let inside = state
            .bounds
            .get()
            .is_some_and(|b| b.contains(&event.position));
        let inside_submenu = state
            .submenu_bounds
            .get()
            .is_some_and(|b| b.contains(&event.position));
        if !inside && !inside_submenu {
            self.close_context_menu(cx);
        }
    }

    /// Executes `action` triggered from the floating context menu.
    #[allow(
        clippy::too_many_lines,
        reason = "central router dispatching all ContextMenuAction variants onto WorkspaceShell"
    )]
    pub(super) fn execute_context_menu_action(
        &mut self,
        action: ContextMenuAction,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        match action {
            ContextMenuAction::OpenGitSubmenu(target) => self.open_git_submenu(&target, cx),
            ContextMenuAction::Git(command, target) => {
                self.execute_git_context_action(command, target, window, cx);
            }
            ContextMenuAction::RunEntryPoint(entry) => {
                let path = self.active_document_key();
                let request =
                    crate::editor::syntax::RunEntryPointRequested::from_entry_point(&entry, path);
                if request.kind == EntryPointKind::HttpRequest {
                    if let Some(editor) = self.active_editor() {
                        let text = editor.read(cx).shared_buffer().snapshot().text();
                        self.run_http_request(&request, &text, cx);
                    }
                } else {
                    self.handle_run_request(&request, cx);
                }
            }
            ContextMenuAction::DebugEntryPoint(entry) => {
                let path = self.active_document_key();
                self.start_debug_for_entry_point(&entry, path, cx);
            }
            ContextMenuAction::EditorGoToDefinition(byte) => {
                self.go_to_definition_at(Some(byte), window, cx);
            }
            ContextMenuAction::EditorFindUsages(byte) => {
                self.find_usages_at_byte(byte, window, cx);
            }
            ContextMenuAction::EditorRefactor => {
                self.trigger_refactor_this(cx);
            }
            ContextMenuAction::CopyRelativePath(rel_path) => {
                let text = rel_path.to_string_lossy().into_owned();
                cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                self.set_notice(
                    StatusKind::Info,
                    format!("Copied relative path: {text}"),
                    cx,
                );
            }
            ContextMenuAction::CopyPathWithLine(rel_path, line) => {
                let text = format!("{}:{line}", rel_path.display());
                cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                self.set_notice(StatusKind::Info, format!("Copied reference: {text}"), cx);
            }
            ContextMenuAction::OpenInExternalApp(rel_path) => {
                self.open_project_node_in_external_app(&rel_path, cx);
            }
            ContextMenuAction::LocalHistorySaveCheckpoint => {
                self.save_shadow_checkpoint("Manual checkpoint", cx);
            }
            ContextMenuAction::LocalHistoryRestoreLatest => {
                self.restore_latest_shadow_checkpoint(window, cx);
            }
            ContextMenuAction::ImageZoom {
                pane_id,
                tab_id,
                mode,
            } => {
                self.update_image_zoom(pane_id, tab_id, mode, cx);
            }
            ContextMenuAction::ImageToggleChessboard { pane_id, tab_id } => {
                self.toggle_image_chessboard(pane_id, tab_id, cx);
            }
            ContextMenuAction::EditorCut => {
                if let Some(editor) = self.active_editor().cloned() {
                    editor.update(cx, |ed, cx| ed.cut_selection(window, cx));
                }
            }
            ContextMenuAction::EditorCopy => {
                if let Some(editor) = self.active_editor().cloned() {
                    editor.update(cx, crate::editor::EditorView::copy_selection);
                }
            }
            ContextMenuAction::EditorPaste => {
                if let Some(editor) = self.active_editor().cloned() {
                    editor.update(cx, |ed, cx| ed.paste_from_clipboard(window, cx));
                }
            }
            ContextMenuAction::EditorToggleLineComment => {
                let prefix = line_comment_prefix(self.active_document_key().as_deref());
                if let Some(editor) = self.active_editor().cloned() {
                    editor.update(cx, |ed, cx| ed.toggle_line_comment(prefix, window, cx));
                }
            }
            ContextMenuAction::EditorReformatCode => {
                let indent_width = usize::from(self.applied_settings.editor.tab_size).max(1);
                if let Some(editor) = self.active_editor().cloned() {
                    editor.update(cx, |ed, cx| ed.reformat_code(indent_width, window, cx));
                }
            }
            ContextMenuAction::ProjectRunTests {
                rel_path,
                is_dir,
                label,
            } => {
                self.run_tests_for_project_node(rel_path, is_dir, label, cx);
            }
            ContextMenuAction::ProjectNewFile => {
                self.open_new_item_modal(NewEntryKind::File, window, cx);
            }
            ContextMenuAction::ProjectNewFolder => {
                self.open_new_item_modal(NewEntryKind::Directory, window, cx);
            }
            ContextMenuAction::ProjectCopyPath(rel_path) => {
                let text = match self.project.root() {
                    Some(root) if rel_path.as_os_str().is_empty() => root.display().to_string(),
                    Some(root) => root.join(&rel_path).display().to_string(),
                    None => rel_path.display().to_string(),
                };
                cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                self.set_notice(StatusKind::Info, format!("Copied path: {text}"), cx);
            }
            ContextMenuAction::ProjectRevealInFinder(rel_path) => {
                self.reveal_project_node_in_file_manager(&rel_path, cx);
            }
            ContextMenuAction::DbGridInspect { .. }
            | ContextMenuAction::DbGridEditCell { .. }
            | ContextMenuAction::DbGridSetNull { .. }
            | ContextMenuAction::DbGridRevertCell { .. }
            | ContextMenuAction::DbGridCopyCell { .. }
            | ContextMenuAction::DbGridCopyFormat { .. }
            | ContextMenuAction::DbGridCopyColumnName(_)
            | ContextMenuAction::DbGridFilterByValue { .. }
            | ContextMenuAction::DbGridAddRow
            | ContextMenuAction::DbGridDeleteRows => {
                self.execute_db_grid_context_action(action, cx);
            }
            db_action => {
                self.execute_db_context_menu_action(db_action, window, cx);
            }
        }
        cx.notify();
    }

    fn execute_db_context_menu_action(
        &mut self,
        action: ContextMenuAction,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        match action {
            ContextMenuAction::DbJumpToData {
                source_id,
                schema,
                table,
            } => {
                self.dispatch_database_command(
                    DatabaseCommand::JumpToData {
                        source_id,
                        schema,
                        table,
                        limit: DB_JUMP_TO_DATA_LIMIT,
                    },
                    window,
                    cx,
                );
            }
            ContextMenuAction::DbGenerateDdl {
                source_id,
                object_kind,
                schema,
                name,
            } => {
                self.dispatch_database_command(
                    DatabaseCommand::GenerateDdl {
                        source_id,
                        object_kind,
                        schema,
                        name,
                    },
                    window,
                    cx,
                );
            }
            ContextMenuAction::DbSendDdlToAgent {
                source_id,
                object_kind,
                schema,
                name,
            } => {
                self.trigger_send_object_ddl_to_agent(
                    source_id,
                    object_kind,
                    schema,
                    name,
                    window,
                    cx,
                );
            }
            ContextMenuAction::DbOpenQueryConsole {
                source_id,
                default_schema,
            } => {
                self.dispatch_database_command(
                    DatabaseCommand::OpenQueryConsole {
                        source_id,
                        default_schema,
                    },
                    window,
                    cx,
                );
            }
            ContextMenuAction::DbCopyQualifiedName(text) => {
                cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                self.set_notice(StatusKind::Info, format!("Copied: {text}"), cx);
            }
            ContextMenuAction::DbRefresh(key) => {
                for cmd in self.db_explorer.refresh_commands_for_key(&key) {
                    self.dispatch_database_command(cmd, window, cx);
                }
            }
            ContextMenuAction::DbConnect(id) => {
                self.dispatch_database_command(DatabaseCommand::Connect(id), window, cx);
            }
            ContextMenuAction::DbDisconnect(id) => {
                self.dispatch_database_command(DatabaseCommand::Disconnect(id), window, cx);
            }
            ContextMenuAction::DbProperties(id) => {
                self.open_add_data_source_modal(Some(&id), window, cx);
            }
            ContextMenuAction::DbDuplicateSource(id) => {
                self.duplicate_data_source(&id, window, cx);
            }
            ContextMenuAction::DbRemoveSource(id) => {
                self.db_explorer.remove_source(&id);
                self.dispatch_database_command(DatabaseCommand::RemoveDataSource(id), window, cx);
            }
            _ => {}
        }
    }

    fn execute_db_grid_context_action(
        &mut self,
        action: ContextMenuAction,
        cx: &mut Context<'_, Self>,
    ) {
        match action {
            ContextMenuAction::DbGridInspect { vis_row, col_idx } => {
                if let Some(grid) = self.db_results.active_grid_mut() {
                    grid.inspect_cell(vis_row, col_idx);
                }
            }
            ContextMenuAction::DbGridEditCell { vis_row, col_idx } => {
                if let Some(grid) = self.db_results.active_grid_mut() {
                    drop(grid.start_inline_edit(vis_row, col_idx));
                }
            }
            ContextMenuAction::DbGridSetNull { vis_row, col_idx } => {
                if let Some(grid) = self.db_results.active_grid_mut() {
                    drop(grid.set_cell_null(vis_row, col_idx));
                }
            }
            ContextMenuAction::DbGridRevertCell { vis_row, col_idx } => {
                if let Some(grid) = self.db_results.active_grid_mut() {
                    grid.revert_cell(vis_row, col_idx);
                }
            }
            ContextMenuAction::DbGridCopyCell { vis_row, col_idx } => {
                if let Some(grid) = self.db_results.active_grid()
                    && let Some(&row_ref) = grid.visible_rows.get(vis_row)
                {
                    let text = grid.cell_value(row_ref, col_idx).to_raw_text();
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                    self.set_notice(StatusKind::Info, "Copied cell value".to_owned(), cx);
                }
            }
            ContextMenuAction::DbGridCopyFormat { format } => {
                self.copy_db_grid_selection_as(format, cx);
            }
            ContextMenuAction::DbGridCopyColumnName(name) => {
                cx.write_to_clipboard(ClipboardItem::new_string(name.clone()));
                self.set_notice(StatusKind::Info, format!("Copied column: {name}"), cx);
            }
            ContextMenuAction::DbGridFilterByValue {
                column_name,
                value_text,
            } => {
                if let Some(grid) = self.db_results.active_grid_mut() {
                    grid.filter.mode = crate::database::FilterMode::Local;
                    grid.set_local_filter(&format!("{column_name}:{value_text}"));
                }
            }
            ContextMenuAction::DbGridAddRow => {
                if let Some(grid) = self.db_results.active_grid_mut() {
                    drop(grid.add_inserted_row());
                }
            }
            ContextMenuAction::DbGridDeleteRows => {
                if let Some(grid) = self.db_results.active_grid_mut() {
                    drop(grid.delete_selected_rows());
                }
            }
            _ => {}
        }
    }

    fn open_syntax_has_tests(&self, rel_path: &Path, cx: &Context<'_, Self>) -> bool {
        self.open_syntax_test_targets(rel_path, cx)
            .is_some_and(|targets| !targets.is_empty())
    }

    fn open_syntax_test_targets(
        &self,
        rel_path: &Path,
        cx: &Context<'_, Self>,
    ) -> Option<Vec<String>> {
        for pane in self.panes.values() {
            for tab in pane.tabs.tabs() {
                if tab.path.as_deref() == Some(rel_path)
                    && let Some(editor) = pane.editors.get(&tab.id)
                    && let Some(syntax) = editor.read(cx).syntax()
                {
                    let classes: Vec<String> = syntax
                        .entry_points()
                        .iter()
                        .filter(|ep| ep.kind == EntryPointKind::JvmTestClass)
                        .map(EntryPoint::qualified_target)
                        .collect();
                    if !classes.is_empty() {
                        return Some(classes);
                    }
                    let methods: Vec<String> = syntax
                        .entry_points()
                        .iter()
                        .filter(|ep| ep.kind == EntryPointKind::JvmTestMethod)
                        .map(EntryPoint::qualified_target)
                        .collect();
                    return Some(methods);
                }
            }
        }
        None
    }

    fn run_tests_for_project_node(
        &mut self,
        rel_path: PathBuf,
        is_dir: bool,
        label: String,
        cx: &mut Context<'_, Self>,
    ) {
        if is_dir {
            let targets = test_package_for_dir(&rel_path)
                .map(|pkg| vec![format!("{pkg}.*")])
                .unwrap_or_default();
            let file = self.project.root().map(|root| {
                if rel_path.as_os_str().is_empty() {
                    root.to_path_buf()
                } else {
                    root.join(&rel_path)
                }
            });
            let req = self
                .test_runner
                .new_request(label, targets, self.project.root_owned(), file);
            self.start_test_run(req, cx);
            return;
        }

        if let Some(targets) = self.open_syntax_test_targets(&rel_path, cx) {
            if targets.is_empty() {
                self.set_notice(
                    StatusKind::Info,
                    format!("No runnable tests found in '{}'", rel_path.display()),
                    cx,
                );
                return;
            }
            let file = self.project.root().map(|root| root.join(&rel_path));
            let req = self
                .test_runner
                .new_request(label, targets, self.project.root_owned(), file);
            self.start_test_run(req, cx);
            return;
        }

        let Some(root) = self.project.root_owned() else {
            if let Some(fqcn) = fallback_fqcn_for_test_file(&rel_path) {
                let req = self.test_runner.new_request(label, vec![fqcn], None, None);
                self.start_test_run(req, cx);
            } else {
                self.set_notice(
                    StatusKind::Info,
                    format!("No runnable tests found in '{}'", rel_path.display()),
                    cx,
                );
            }
            return;
        };

        let abs_path = root.join(&rel_path);
        let engine = self.syntax_engine.clone();
        let rel_clone = rel_path.clone();
        let abs_clone = abs_path.clone();
        let bg = cx.background_executor().spawn(async move {
            resolve_file_test_targets_on_disk(&abs_clone, &rel_clone, engine)
        });
        cx.spawn(async move |this, cx| {
            let result = bg.await;
            drop(this.update(cx, |this, cx| match result {
                Ok(targets) if targets.is_empty() => {
                    this.set_notice(
                        StatusKind::Info,
                        format!("No runnable tests found in '{}'", rel_path.display()),
                        cx,
                    );
                }
                Ok(targets) => {
                    let req = this.test_runner.new_request(
                        label,
                        targets,
                        this.project.root_owned(),
                        Some(abs_path),
                    );
                    this.start_test_run(req, cx);
                    cx.notify();
                }
                Err(err) => {
                    this.set_notice(StatusKind::Error, err, cx);
                }
            }));
        })
        .detach();
    }

    fn reveal_project_node_in_file_manager(&mut self, rel_path: &Path, cx: &mut Context<'_, Self>) {
        let Some(root) = self.project.root() else {
            self.set_notice(
                StatusKind::Info,
                "Reveal in Finder is only available for projects opened from disk".to_owned(),
                cx,
            );
            return;
        };
        let is_root = rel_path.as_os_str().is_empty();
        let abs_path = if is_root {
            root.to_path_buf()
        } else {
            root.join(rel_path)
        };
        let bg = cx
            .background_executor()
            .spawn(async move { reveal_in_os_file_manager(&abs_path, is_root) });
        cx.spawn(async move |this, cx| {
            if let Err(err) = bg.await {
                drop(this.update(cx, |this, cx| {
                    this.set_notice(StatusKind::Error, err, cx);
                }));
            }
        })
        .detach();
    }

    fn open_project_node_in_external_app(&mut self, rel_path: &Path, cx: &mut Context<'_, Self>) {
        let abs_path = if rel_path.is_absolute() {
            rel_path.to_path_buf()
        } else if let Some(root) = self.project.root() {
            root.join(rel_path)
        } else {
            self.set_notice(
                StatusKind::Info,
                "Open in External App requires a project opened from disk".to_owned(),
                cx,
            );
            return;
        };
        let bg = cx
            .background_executor()
            .spawn(async move { open_in_os_default_app(&abs_path) });
        cx.spawn(async move |this, cx| {
            if let Err(err) = bg.await {
                drop(this.update(cx, |this, cx| {
                    this.set_notice(StatusKind::Error, err, cx);
                }));
            }
        })
        .detach();
    }

    fn find_usages_at_byte(
        &mut self,
        byte: usize,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let return_focus = window.focused(cx);
        let query = self.active_editor().and_then(|ed| {
            let view = ed.read(cx);
            if let Some(sel) = view.primary_selection_text().filter(|s| !s.contains('\n')) {
                return Some(sel);
            }
            let text = view.shared_buffer().snapshot().text();
            extract_identifier_at_byte(&text, byte)
        });
        let generation = self.find_in_files.open(query.as_deref(), return_focus);
        window.focus(self.find_in_files.focus_handle());
        self.schedule_find_in_files_search(generation, cx);
        cx.notify();
    }

    fn open_git_target_on_remote(&mut self, rel_path: Option<String>, cx: &mut Context<'_, Self>) {
        let Some(repo) = self.git_repo.clone() else {
            self.set_notice(StatusKind::Warning, "No Git repository".to_owned(), cx);
            return;
        };
        let bg = cx.background_executor().spawn(async move {
            let url = repo
                .remote_web_url(rel_path.as_deref())
                .map_err(|e| e.to_string())?;
            open_url_in_os_browser(&url)?;
            Ok::<String, String>(url)
        });
        cx.spawn(async move |this, cx| {
            let outcome = bg.await;
            drop(this.update(cx, |this, cx| match outcome {
                Ok(url) => this.set_notice(StatusKind::Info, format!("Opened {url}"), cx),
                Err(err) => this.set_notice(StatusKind::Error, err, cx),
            }));
        })
        .detach();
    }

    fn show_git_remotes(&mut self, cx: &mut Context<'_, Self>) {
        let Some(repo) = self.git_repo.clone() else {
            self.set_notice(StatusKind::Warning, "No Git repository".to_owned(), cx);
            return;
        };
        let bg = cx.background_executor().spawn(async move {
            let list = repo.list_remotes().map_err(|e| e.to_string())?;
            let web = repo.remote_web_url(None).ok();
            Ok::<(String, Option<String>), String>((list, web))
        });
        cx.spawn(async move |this, cx| {
            let outcome = bg.await;
            drop(this.update(cx, |this, cx| match outcome {
                Ok((list, web)) => {
                    let summary = list
                        .lines()
                        .next()
                        .unwrap_or("No Git remotes configured")
                        .to_owned();
                    if let Some(url) = web {
                        cx.write_to_clipboard(ClipboardItem::new_string(url.clone()));
                        this.set_notice(
                            StatusKind::Info,
                            format!("Remotes: {summary} (copied {url})"),
                            cx,
                        );
                    } else {
                        this.set_notice(StatusKind::Info, format!("Remotes: {summary}"), cx);
                    }
                }
                Err(err) => this.set_notice(StatusKind::Error, err, cx),
            }));
        })
        .detach();
    }

    /// Renders the floating context menu overlay when open.
    pub(super) fn render_context_menu_overlay(
        &self,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Option<Stateful<Div>> {
        let state = self.context_menu.as_ref()?;
        let main = self.render_context_menu_card(
            &state.model,
            Rc::clone(&state.bounds),
            "workspace-context-menu",
            p,
            cx,
        );
        let mut overlay = div()
            .id("workspace-context-overlay")
            .absolute()
            .inset_0()
            .child(main);
        if let Some(submenu) = state.submenu.as_ref() {
            overlay = overlay.child(self.render_context_menu_card(
                submenu,
                Rc::clone(&state.submenu_bounds),
                "workspace-git-submenu",
                p,
                cx,
            ));
        }
        Some(overlay)
    }

    #[allow(
        clippy::too_many_lines,
        reason = "single GPUI element tree for one popup card"
    )]
    fn render_context_menu_card(
        &self,
        model: &ContextMenuModel,
        bounds_slot: Rc<Cell<Option<Bounds<Pixels>>>>,
        card_id: &'static str,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> Stateful<Div> {
        let theme = cx.global::<KovaTheme>();
        let elevated = hsla_from_rgba(theme.surfaces().elevated);
        let border_strong = hsla_from_rgba(theme.borders().strong);
        let width = CONTEXT_MENU_WIDTH_PX;
        let height = model.estimated_height();
        let (x, y) =
            compute_context_menu_origin(model.anchor_px(), width, height, self.viewport_px);
        let selected = model.selected_index();

        let mut menu = div()
            .id(card_id)
            .absolute()
            .left(px(x))
            .top(px(y))
            .w(px(width))
            .p(px(CONTEXT_MENU_PADDING_PX))
            .flex()
            .flex_col()
            .rounded(px(10.0))
            .bg(elevated)
            .border_1()
            .border_color(border_strong)
            .shadow_lg()
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .child(
                canvas(
                    move |bounds, _, _| {
                        bounds_slot.set(Some(bounds));
                    },
                    |_, (), _, _| {},
                )
                .absolute()
                .size_full(),
            );

        for (idx, item) in model.items().iter().enumerate() {
            match item {
                ContextMenuItem::Separator => {
                    menu = menu.child(
                        div()
                            .h(px(CONTEXT_MENU_SEPARATOR_HEIGHT_PX))
                            .w_full()
                            .flex()
                            .items_center()
                            .px(px(6.0))
                            .child(div().h(px(1.0)).w_full().bg(p.border_subtle)),
                    );
                }
                ContextMenuItem::Action {
                    id,
                    icon,
                    label,
                    shortcut,
                    enabled,
                    action,
                } => {
                    let is_selected = selected == Some(idx);
                    let fg = if *enabled {
                        p.text_primary
                    } else {
                        p.text_muted
                    };
                    let run_icon_color = if *enabled { p.run_icon } else { p.text_muted };
                    let git_icon_color = if *enabled {
                        p.text_secondary
                    } else {
                        p.text_muted
                    };
                    let icon_slot = match icon {
                        ContextMenuIcon::Run => div()
                            .w(px(16.0))
                            .h(px(16.0))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(render_run_play_icon(run_icon_color)),
                        ContextMenuIcon::Debug => div()
                            .w(px(16.0))
                            .h(px(16.0))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(render_tool_icon(DockToolId::Debug, run_icon_color)),
                        ContextMenuIcon::Git => div()
                            .w(px(16.0))
                            .h(px(16.0))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(render_git_menu_icon(action, git_icon_color)),
                        ContextMenuIcon::None => div().w(px(16.0)).h(px(16.0)).flex_none(),
                    };

                    let mut row = div()
                        .id((card_id, idx))
                        .h(px(CONTEXT_MENU_ROW_HEIGHT_PX))
                        .w_full()
                        .px(px(9.0))
                        .rounded(px(6.0))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .text_size(px(12.0))
                        .text_color(fg);

                    if *enabled {
                        let action = action.clone();
                        let hover_action = action.clone();
                        let _ = id;
                        row = row.cursor_pointer().hover(move |s| s.bg(p.hover)).on_click(
                            cx.listener(move |this, _: &ClickEvent, window, cx| {
                                cx.stop_propagation();
                                if !matches!(action, ContextMenuAction::OpenGitSubmenu(_)) {
                                    this.close_context_menu(cx);
                                }
                                this.execute_context_menu_action(action.clone(), window, cx);
                            }),
                        );
                        if let ContextMenuAction::OpenGitSubmenu(target) = hover_action {
                            row = row.on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                                if *hovered {
                                    this.open_git_submenu(&target, cx);
                                }
                            }));
                        }
                    } else {
                        row = row.opacity(0.5);
                    }
                    if is_selected && *enabled {
                        row = row.bg(p.active);
                    }

                    let left = div()
                        .flex_1()
                        .min_w(px(0.0))
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .overflow_hidden()
                        .child(icon_slot)
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.0))
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .child(label.clone()),
                        );
                    row = row.child(left);
                    if let Some(sc) = shortcut {
                        row = row.child(
                            div()
                                .flex_none()
                                .font_family("JetBrains Mono")
                                .text_size(px(10.5))
                                .text_color(p.text_muted)
                                .whitespace_nowrap()
                                .child(*sc),
                        );
                    }
                    menu = menu.child(row);
                }
            }
        }

        menu
    }
}

/// Crisp 13×13 vector icons for Git context submenu items (replaces inconsistent Unicode glyphs).
fn render_git_menu_icon(action: &ContextMenuAction, color: gpui::Hsla) -> gpui::AnyElement {
    enum GitGlyph {
        Plus,
        History,
        ArrowUpRight,
        ArrowDownLeft,
        ArrowDown,
        Undo,
        Branch,
        Merge,
        Rebase,
        Diff,
    }
    let glyph = match action {
        ContextMenuAction::Git(
            GitContextCommand::Add | GitContextCommand::NewBranch | GitContextCommand::NewTag,
            _,
        ) => GitGlyph::Plus,
        ContextMenuAction::Git(
            GitContextCommand::ShowHistory | GitContextCommand::ShowSelectionHistory,
            _,
        ) => GitGlyph::History,
        ContextMenuAction::Git(
            GitContextCommand::Push
            | GitContextCommand::OpenOnRemote
            | GitContextCommand::ShowRemotes,
            _,
        ) => GitGlyph::ArrowUpRight,
        ContextMenuAction::Git(GitContextCommand::Pull, _) => GitGlyph::ArrowDownLeft,
        ContextMenuAction::Git(GitContextCommand::Fetch, _) => GitGlyph::ArrowDown,
        ContextMenuAction::Git(GitContextCommand::Rollback | GitContextCommand::ResetHead, _) => {
            GitGlyph::Undo
        }
        ContextMenuAction::Git(GitContextCommand::Branches, _) => GitGlyph::Branch,
        ContextMenuAction::Git(GitContextCommand::Merge, _) => GitGlyph::Merge,
        ContextMenuAction::Git(GitContextCommand::Rebase, _) => GitGlyph::Rebase,
        _ => GitGlyph::Diff,
    };
    crate::dock::project_icons::vector_icon(13.0, 13.0, move |ox, oy, window| {
        let segs: &[&[(f32, f32)]] = match glyph {
            GitGlyph::Plus => &[&[(6.5, 2.5), (6.5, 10.5)], &[(2.5, 6.5), (10.5, 6.5)]],
            GitGlyph::History => &[
                &[(6.5, 3.2), (6.5, 6.8), (9.2, 8.2)],
                &[
                    (2.2, 6.5),
                    (3.4, 3.4),
                    (6.5, 2.2),
                    (9.6, 3.4),
                    (10.8, 6.5),
                    (9.6, 9.6),
                    (6.5, 10.8),
                    (3.4, 9.6),
                ],
            ],
            GitGlyph::ArrowUpRight => &[
                &[(3.2, 9.8), (9.8, 3.2)],
                &[(5.0, 3.2), (9.8, 3.2), (9.8, 8.0)],
            ],
            GitGlyph::ArrowDownLeft => &[
                &[(9.8, 3.2), (3.2, 9.8)],
                &[(3.2, 5.0), (3.2, 9.8), (8.0, 9.8)],
            ],
            GitGlyph::ArrowDown => &[
                &[(6.5, 2.4), (6.5, 10.0)],
                &[(3.4, 7.0), (6.5, 10.2), (9.6, 7.0)],
            ],
            GitGlyph::Undo => &[
                &[(4.8, 3.0), (2.4, 5.2), (4.8, 7.4)],
                &[
                    (2.8, 5.2),
                    (8.6, 5.2),
                    (10.2, 6.8),
                    (10.2, 8.4),
                    (8.6, 10.0),
                    (5.0, 10.0),
                ],
            ],
            GitGlyph::Branch => &[
                &[(3.6, 2.4), (3.6, 10.6)],
                &[(9.4, 3.4), (9.4, 5.8), (3.6, 8.4)],
            ],
            GitGlyph::Merge => &[
                &[(3.6, 2.4), (3.6, 10.6)],
                &[(9.4, 10.6), (9.4, 7.6), (3.6, 4.6)],
            ],
            GitGlyph::Rebase => &[
                &[(6.5, 10.6), (6.5, 2.8)],
                &[(3.6, 5.6), (6.5, 2.6), (9.4, 5.6)],
                &[(3.0, 10.6), (10.0, 10.6)],
            ],
            GitGlyph::Diff => &[
                &[(2.4, 4.6), (10.2, 4.6)],
                &[(7.8, 2.4), (10.2, 4.6), (7.8, 6.8)],
                &[(10.6, 8.8), (2.8, 8.8)],
                &[(5.2, 6.6), (2.8, 8.8), (5.2, 11.0)],
            ],
        };
        crate::dock::project_icons::stroke_segments(window, 1.2, color, segs, ox, oy);
    })
}

fn resolve_file_test_targets_on_disk(
    abs_path: &Path,
    rel_path: &Path,
    existing_engine: Option<Arc<SyntaxEngine>>,
) -> Result<Vec<String>, String> {
    let source = std::fs::read_to_string(abs_path)
        .map_err(|err| format!("Cannot read '{}': {err}", rel_path.display()))?;
    let Some(lang) = detect_language(rel_path) else {
        return Ok(fallback_fqcn_for_test_file(rel_path).into_iter().collect());
    };
    let engine = if let Some(engine) = existing_engine {
        engine
    } else {
        let registry =
            LanguageRegistry::builtin().map_err(|err| format!("Syntax registry error: {err}"))?;
        Arc::new(
            SyntaxEngine::new(registry.clone(), SyntaxEngineConfig::default())
                .map_err(|err| format!("Syntax engine error: {err}"))?,
        )
    };
    let snapshot = Buffer::from_text(&source).snapshot();
    let tree = engine
        .parse_sync(lang, &snapshot, None)
        .map_err(|err| format!("Cannot parse '{}': {err}", rel_path.display()))?;
    let eps = detect_entry_points(&tree, &snapshot);
    let classes: Vec<String> = eps
        .iter()
        .filter(|ep| ep.kind == EntryPointKind::JvmTestClass)
        .map(EntryPoint::qualified_target)
        .collect();
    if !classes.is_empty() {
        return Ok(classes);
    }
    let methods: Vec<String> = eps
        .iter()
        .filter(|ep| ep.kind == EntryPointKind::JvmTestMethod)
        .map(EntryPoint::qualified_target)
        .collect();
    Ok(methods)
}

fn reveal_in_os_file_manager(abs_path: &Path, is_root: bool) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    let status = if is_root {
        std::process::Command::new("open").arg(abs_path).status()
    } else {
        std::process::Command::new("open")
            .arg("-R")
            .arg(abs_path)
            .status()
    };

    #[cfg(target_os = "windows")]
    let status = if is_root {
        std::process::Command::new("explorer")
            .arg(abs_path)
            .status()
    } else {
        std::process::Command::new("explorer")
            .arg(format!("/select,{}", abs_path.display()))
            .status()
    };

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let status = {
        let _ = is_root;
        let dir = if abs_path.is_dir() {
            abs_path
        } else {
            abs_path.parent().unwrap_or(abs_path)
        };
        std::process::Command::new("xdg-open").arg(dir).status()
    };

    match status {
        Ok(exit) if exit.success() => Ok(()),
        Ok(exit) => Err(format!("File manager exited with status {exit}")),
        Err(err) => Err(format!("Cannot open file manager: {err}")),
    }
}

fn open_in_os_default_app(abs_path: &Path) -> Result<(), String> {
    let status = if cfg!(target_os = "macos") {
        std::process::Command::new("open").arg(abs_path).status()
    } else if cfg!(target_os = "windows") {
        std::process::Command::new("cmd")
            .args(["/C", "start", ""])
            .arg(abs_path)
            .status()
    } else {
        std::process::Command::new("xdg-open")
            .arg(abs_path)
            .status()
    };
    match status {
        Ok(exit) if exit.success() => Ok(()),
        Ok(exit) => Err(format!("External app launcher exited with status {exit}")),
        Err(err) => Err(format!("Cannot open external app: {err}")),
    }
}

fn open_url_in_os_browser(url: &str) -> Result<(), String> {
    let status = if cfg!(target_os = "macos") {
        std::process::Command::new("open").arg(url).status()
    } else if cfg!(target_os = "windows") {
        std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .status()
    } else {
        std::process::Command::new("xdg-open").arg(url).status()
    };
    match status {
        Ok(exit) if exit.success() => Ok(()),
        Ok(exit) => Err(format!("Browser launcher exited with status {exit}")),
        Err(err) => Err(format!("Cannot open browser: {err}")),
    }
}

fn parse_reset_head_input(raw: &str) -> Option<(GitResetMode, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut parts = trimmed.split_whitespace();
    let first = parts.next()?;
    if let Some(rest) = parts.next() {
        let mode = match first.to_ascii_lowercase().as_str() {
            "soft" | "--soft" => Some(GitResetMode::Soft),
            "mixed" | "--mixed" => Some(GitResetMode::Mixed),
            "hard" | "--hard" => Some(GitResetMode::Hard),
            _ => None,
        };
        if let Some(mode) = mode {
            return Some((mode, rest.to_owned()));
        }
    }
    Some((GitResetMode::Mixed, first.to_owned()))
}

fn extract_identifier_at_byte(text: &str, byte: usize) -> Option<String> {
    if text.is_empty() {
        return None;
    }
    let idx = byte.min(text.len());
    let is_ident = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    let mut start = idx;
    for (pos, ch) in text[..idx].char_indices().rev() {
        if is_ident(ch) {
            start = pos;
        } else {
            break;
        }
    }
    let mut end = idx;
    for (rel, ch) in text[idx..].char_indices() {
        if is_ident(ch) {
            end = idx + rel + ch.len_utf8();
        } else {
            break;
        }
    }
    (end > start).then(|| text[start..end].to_owned())
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::expect_used,
        clippy::unwrap_used,
        reason = "unit tests assert deterministic context menu construction, clamping, and key navigation"
    )]

    use kova_syntax::GutterIconRole;

    use super::*;

    fn sample_method(name: &str, class: &str) -> EntryPoint {
        EntryPoint {
            id: format!("com.kova.{class}#{name}"),
            kind: EntryPointKind::JvmTestMethod,
            icon_role: GutterIconRole::Run,
            label: format!("Run '{class}.{name}()'"),
            line: 5,
            start_line: 4,
            end_line: 8,
            byte_range: 10..40,
            package_name: Some("com.kova".to_owned()),
            class_name: Some(class.to_owned()),
            method_name: Some(name.to_owned()),
            request_index: None,
            http_method: None,
            http_url: None,
        }
    }

    fn sample_class(class: &str) -> EntryPoint {
        EntryPoint {
            id: format!("com.kova.{class}"),
            kind: EntryPointKind::JvmTestClass,
            icon_role: GutterIconRole::RunAll,
            label: format!("Run '{class}'"),
            line: 2,
            start_line: 2,
            end_line: 20,
            byte_range: 0..100,
            package_name: Some("com.kova".to_owned()),
            class_name: Some(class.to_owned()),
            method_name: None,
            request_index: None,
            http_method: None,
            http_url: None,
        }
    }

    #[test]
    fn editor_menu_for_test_method_class_and_read_only_states() {
        let method = sample_method(
            "should calculate total with very long Spock feature description exceeding forty four chars",
            "OrderSpec",
        );
        let class = sample_class("OrderSpec");

        // Inside test method + enclosing class.
        let items = build_editor_context_menu(EditorContextMenuInput {
            enclosing: EnclosingEntryPoints {
                method: Some(&method),
                class: Some(&class),
            },
            clicked_byte: 25,
            can_go_to_definition: true,
            read_only: false,
            can_paste: true,
            macos: true,
        });
        let labels: Vec<&str> = items
            .iter()
            .filter_map(|item| match item {
                ContextMenuItem::Action { label, .. } => Some(label.as_str()),
                ContextMenuItem::Separator => None,
            })
            .collect();
        assert!(labels[0].starts_with("Run 'should calculate total"));
        assert!(labels[0].contains('…'));
        assert!(labels[1].starts_with("Debug 'should calculate total"));
        assert_eq!(labels[2], "Run 'OrderSpec'");
        assert_eq!(labels[3], "Debug 'OrderSpec'");
        assert_eq!(labels[4], "Go to Definition");
        assert_eq!(labels[5], "Cut");
        assert_eq!(labels[6], "Copy");
        assert_eq!(labels[7], "Paste");
        assert_eq!(labels[8], "Toggle Line Comment");
        assert_eq!(labels[9], "Reformat Code");

        // Underlying EntryPoint retains full untruncated target.
        if let ContextMenuItem::Action {
            action: ContextMenuAction::RunEntryPoint(ep),
            ..
        } = &items[0]
        {
            assert_eq!(
                ep.qualified_target(),
                "com.kova.OrderSpec#should calculate total with very long Spock feature description exceeding forty four chars"
            );
        } else {
            panic!("expected RunEntryPoint");
        }

        // Inside test class outside any method.
        let class_only = build_editor_context_menu(EditorContextMenuInput {
            enclosing: EnclosingEntryPoints {
                method: None,
                class: Some(&class),
            },
            clicked_byte: 5,
            can_go_to_definition: false,
            read_only: true,
            can_paste: false,
            macos: false,
        });
        assert!(matches!(
            &class_only[0],
            ContextMenuItem::Action { label, .. } if label == "Run 'OrderSpec'"
        ));
        assert!(matches!(
            &class_only[1],
            ContextMenuItem::Action { label, .. } if label == "Debug 'OrderSpec'"
        ));
        // Read-only disables Cut, Paste, Toggle Line Comment, Reformat Code; Copy stays enabled.
        for item in &class_only {
            if let ContextMenuItem::Action { id, enabled, .. } = item {
                match *id {
                    "go-to-definition"
                    | "cut"
                    | "paste"
                    | "toggle-line-comment"
                    | "reformat-code" => assert!(!enabled, "{id} should be disabled"),
                    _ => assert!(*enabled, "{id} should be enabled"),
                }
            }
        }
    }

    #[test]
    fn project_tree_menu_distinguishes_test_and_non_test_nodes() {
        let test_items = build_project_tree_context_menu(
            PathBuf::from("src/test/groovy/com/kova/OrderSpec.groovy"),
            "OrderSpec.groovy",
            false,
            true,
            true,
            false,
        );
        assert!(matches!(
            &test_items[0],
            ContextMenuItem::Action { label, .. } if label == "Run Tests in 'OrderSpec.groovy'"
        ));
        assert!(test_items.iter().any(|item| matches!(
            item,
            ContextMenuItem::Action { label, .. } if label == "Reveal in Finder"
        )));

        let plain_items = build_project_tree_context_menu(
            PathBuf::from("README.md"),
            "README.md",
            false,
            false,
            false,
            false,
        );
        assert!(matches!(
            &plain_items[0],
            ContextMenuItem::Action { label, .. } if label == "New File..."
        ));
        assert!(plain_items.iter().any(|item| matches!(
            item,
            ContextMenuItem::Action { label, .. } if label == "Show in File Manager"
        )));
    }

    #[test]
    fn viewport_clamping_and_keyboard_navigation_work() {
        let origin = compute_context_menu_origin((1400.0, 880.0), 272.0, 260.0, (1440.0, 900.0));
        assert!((origin.0 - (1440.0 - 272.0 - 8.0)).abs() < 0.01);
        assert!((origin.1 - (900.0 - 260.0 - 8.0)).abs() < 0.01);

        let items = build_editor_context_menu(EditorContextMenuInput {
            enclosing: EnclosingEntryPoints::default(),
            clicked_byte: 0,
            can_go_to_definition: false,
            read_only: false,
            can_paste: false,
            macos: true,
        });
        let mut model = ContextMenuModel::new((100.0, 100.0), items);
        // First enabled item is `Cut` (index 2, skipping disabled `Go to Definition` and separator).
        assert_eq!(
            model.handle_key(&Keystroke::parse("down").unwrap()),
            ContextMenuKeyOutcome::Consumed
        );
        assert_eq!(model.selected_action(), Some(&ContextMenuAction::EditorCut));
        assert_eq!(
            model.handle_key(&Keystroke::parse("down").unwrap()),
            ContextMenuKeyOutcome::Consumed
        );
        assert_eq!(
            model.selected_action(),
            Some(&ContextMenuAction::EditorCopy)
        );
        assert_eq!(
            model.handle_key(&Keystroke::parse("enter").unwrap()),
            ContextMenuKeyOutcome::Activate
        );
        assert_eq!(
            model.handle_key(&Keystroke::parse("escape").unwrap()),
            ContextMenuKeyOutcome::Close
        );
    }

    #[test]
    fn database_context_menu_covers_table_source_schema_and_objects() {
        let src_id = DataSourceId("pg-prod".to_owned());
        let table_node = DbNodeKey::Table(src_id.clone(), "public".to_owned(), "orders".to_owned());
        let table_items = build_database_context_menu(
            &table_node,
            Some(&ConnectionStatus::Connected {
                server_version: Some("16.4".to_owned()),
            }),
            Some("\"public\".\"orders\"".to_owned()),
            true,
        );
        let table_labels: Vec<&str> = table_items
            .iter()
            .filter_map(|item| match item {
                ContextMenuItem::Action { label, .. } => Some(label.as_str()),
                ContextMenuItem::Separator => None,
            })
            .collect();
        assert_eq!(
            table_labels,
            vec![
                "Jump to Data",
                "Generate DDL",
                "Send DDL to Agent",
                "Open Query Console",
                "Copy Qualified Name",
                "Refresh",
            ]
        );
        assert!(matches!(
            &table_items[0],
            ContextMenuItem::Action {
                action: ContextMenuAction::DbJumpToData { table, .. },
                ..
            } if table == "orders"
        ));

        let ds_node = DbNodeKey::DataSource(src_id.clone());
        let disconnected_items = build_database_context_menu(
            &ds_node,
            Some(&ConnectionStatus::Disconnected),
            None,
            false,
        );
        assert!(disconnected_items.iter().any(|i| matches!(
            i,
            ContextMenuItem::Action {
                action: ContextMenuAction::DbConnect(_),
                ..
            }
        )));
        assert!(disconnected_items.iter().any(|i| matches!(
            i,
            ContextMenuItem::Action {
                action: ContextMenuAction::DbDuplicateSource(_),
                ..
            }
        )));

        let connected_items = build_database_context_menu(
            &ds_node,
            Some(&ConnectionStatus::Connected {
                server_version: None,
            }),
            None,
            false,
        );
        assert!(connected_items.iter().any(|i| matches!(
            i,
            ContextMenuItem::Action {
                action: ContextMenuAction::DbDisconnect(_),
                ..
            }
        )));

        let idx_node = DbNodeKey::Index(src_id, "public".to_owned(), "idx_orders".to_owned());
        let idx_items =
            build_database_context_menu(&idx_node, None, Some("idx_orders".to_owned()), false);
        assert!(idx_items.iter().any(|i| matches!(
            i,
            ContextMenuItem::Action {
                action: ContextMenuAction::DbGenerateDdl {
                    object_kind: DbObjectKind::Index,
                    ..
                },
                ..
            }
        )));
    }

    #[test]
    fn db_grid_menu_respects_editable_nullable_and_dirty_flags() {
        let ro_items = build_grid_context_menu(GridContextMenuInput {
            vis_row: 0,
            col_idx: 1,
            column_name: "status".to_owned(),
            cell_display: "paid".to_owned(),
            editable: false,
            nullable: false,
            is_blob: false,
            is_dirty: false,
            macos: true,
        });
        assert!(ro_items.iter().any(|item| matches!(
            item,
            ContextMenuItem::Action {
                id: "db-grid-inspect",
                enabled: true,
                ..
            }
        )));
        assert!(ro_items.iter().any(|item| matches!(
            item,
            ContextMenuItem::Action {
                id: "db-grid-edit",
                enabled: false,
                ..
            }
        )));
        assert!(ro_items.iter().any(|item| matches!(
            item,
            ContextMenuItem::Action {
                id: "db-grid-set-null",
                enabled: false,
                ..
            }
        )));
        assert!(!ro_items.iter().any(|item| matches!(
            item,
            ContextMenuItem::Action {
                id: "db-grid-revert-cell",
                ..
            }
        )));

        let dirty_items = build_grid_context_menu(GridContextMenuInput {
            vis_row: 0,
            col_idx: 1,
            column_name: "notes".to_owned(),
            cell_display: "hello".to_owned(),
            editable: true,
            nullable: true,
            is_blob: false,
            is_dirty: true,
            macos: false,
        });
        assert!(dirty_items.iter().any(|item| matches!(
            item,
            ContextMenuItem::Action {
                id: "db-grid-edit",
                enabled: true,
                ..
            }
        )));
        assert!(dirty_items.iter().any(|item| matches!(
            item,
            ContextMenuItem::Action {
                id: "db-grid-set-null",
                enabled: true,
                shortcut: Some("Del"),
                ..
            }
        )));
        assert!(dirty_items.iter().any(|item| matches!(
            item,
            ContextMenuItem::Action {
                id: "db-grid-revert-cell",
                enabled: true,
                ..
            }
        )));
    }
    #[test]
    fn git_submenu_matches_reference_order_and_target_rules() {
        let target = GitContextTarget {
            path: Some("src/main.rs".to_owned()),
            selection: Some("fn main".to_owned()),
        };
        let items = build_git_submenu(&target, true);
        let labels: Vec<_> = items
            .iter()
            .filter_map(|item| match item {
                ContextMenuItem::Action { label, .. } => Some(label.as_str()),
                ContextMenuItem::Separator => None,
            })
            .collect();
        assert_eq!(
            labels,
            vec![
                "Commit File...",
                "Add",
                "Annotate with Git Blame",
                "Show Diff",
                "Compare with Revision...",
                "Compare with Branch or Tag...",
                "Show History",
                "Show History for Selection...",
                "Show Current Revision",
                "Rollback...",
                "Push...",
                "Pull...",
                "Fetch",
                "Merge...",
                "Rebase...",
                "Branches...",
                "New Branch...",
                "New Tag...",
                "Reset HEAD...",
                "Stash Changes...",
                "Unstash Changes...",
                "Open on GitHub / GitLab",
                "Show Remotes",
            ]
        );
        assert_eq!(
            parse_reset_head_input("HEAD~1"),
            Some((GitResetMode::Mixed, "HEAD~1".to_owned()))
        );
        assert_eq!(
            parse_reset_head_input("soft HEAD~2"),
            Some((GitResetMode::Soft, "HEAD~2".to_owned()))
        );
        assert_eq!(
            parse_reset_head_input("hard origin/main"),
            Some((GitResetMode::Hard, "origin/main".to_owned()))
        );
        assert_eq!(
            extract_identifier_at_byte("fn handle_order(id: u64)", 6).as_deref(),
            Some("handle_order")
        );
        assert!(items.iter().any(|item| matches!(
            item,
            ContextMenuItem::Action {
                id: "show-diff",
                shortcut: Some("⌘D"),
                enabled: true,
                ..
            }
        )));
        assert!(matches!(
            git_parent_item(target.clone()),
            ContextMenuItem::Action {
                action: ContextMenuAction::OpenGitSubmenu(_),
                ..
            }
        ));
        let without_selection = build_git_submenu(
            &GitContextTarget {
                selection: None,
                ..target
            },
            false,
        );
        assert!(without_selection.iter().any(|item| matches!(
            item,
            ContextMenuItem::Action {
                id: "selection-history",
                enabled: false,
                ..
            }
        )));
    }

    #[test]
    fn git_submenu_keyboard_skips_separators_and_disabled_selection_history() {
        let target = GitContextTarget {
            path: Some("src/main.rs".to_owned()),
            selection: None,
        };
        let mut model = ContextMenuModel::new((30.0, 40.0), build_git_submenu(&target, true));
        model.move_selection(1);
        assert_eq!(
            model.selected_action(),
            Some(&ContextMenuAction::Git(
                GitContextCommand::CommitFile,
                target.clone()
            ))
        );
        for _ in 0..7 {
            model.move_selection(1);
        }
        assert_eq!(
            model.selected_action(),
            Some(&ContextMenuAction::Git(
                GitContextCommand::ShowCurrentRevision,
                target
            ))
        );
    }
}
