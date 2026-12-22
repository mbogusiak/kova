//! Git presentation layer (KOVA-043, KOVA-060, KOVA-080): gutter diff markers, inline blame,
//! the `Cmd+K` commit panel, the Git Branches popup, the Diff Viewer, the 3-way Merge
//! Resolver and the Git Log. All `gix` work runs in `kova_tools` on the background executor.

pub mod batch_review;
pub mod branches_popup;
pub mod commit_panel;
pub mod diff_viewer;
pub mod gutter;
pub mod log_panel;
pub mod merge_resolver;
mod syntax;

use gpui::{App, KeyBinding};
use kova_core::builtin_actions::ids;
use kova_core::keymap::presets::jetbrains_keymap_layer_ref;
use kova_core::{KeyChord, KeyStep, Platform};

pub use batch_review::{
    BatchReviewDiffSnapshot, BatchReviewDraft, BatchReviewError, BatchReviewFile,
    BatchReviewHandoffOutcome, BatchReviewHandoffPayload, BatchReviewHostCommand,
    BatchReviewHostSink, BatchReviewStepperSnapshot, BatchReviewStore, BatchReviewWorktreeState,
    DEFAULT_EXCERPT_CONTEXT_LINES, DiffRowAnchor, DiffSide, NewReviewComment, RemappedRange,
    ReviewComment, ReviewCommentId, ReviewLineRange, extract_diff_excerpt, format_handoff_payload,
    remap_range_after_diff, row_to_review_anchor, sanitize_handoff_text,
};
pub use branches_popup::{
    BranchesKeyOutcome, BranchesMode, BranchesPopup, BranchesPopupEvent, BranchesPopupModel,
    BranchesRow, UnsavedFilesCheck, WorkspaceGitRepo,
};
pub use commit_panel::{
    AiCommitMessageRequest, AiCommitMessageSink, CheckState, CommitPanel, CommitPanelEvent,
    CommitPanelModel, StageOp,
};
pub use diff_viewer::{
    DIFF_TAB_PREFIX, DIFF_VIEWER_KEY_CONTEXT, DiffSource, DiffViewMode, DiffViewerEvent,
    DiffViewerModel, DiffViewerView,
};
pub use gutter::EditorGitState;
pub use log_panel::{GitLogEvent, GitLogModel, GitLogPanel};
pub use merge_resolver::{
    MERGE_TAB_PREFIX, MergeResolverEvent, MergeResolverModel, MergeResolverView, MergeRow,
    merge_tab_key, merge_tab_key_for_worktree,
};

/// Whether `key` is a virtual tab key owned by a Diff Viewer or Merge Resolver tab.
#[must_use]
pub fn is_git_view_key(key: &std::path::Path) -> bool {
    let key = key.to_string_lossy();
    key.starts_with(DIFF_TAB_PREFIX) || key.starts_with(MERGE_TAB_PREFIX)
}

/// Key context set on the workspace shell root; workspace-wide bindings apply inside it.
pub const WORKSPACE_KEY_CONTEXT: &str = "KovaWorkspace";

/// Key context set on the commit panel root.
pub const COMMIT_PANEL_KEY_CONTEXT: &str = "KovaCommitPanel";

/// Key context set on the Git Branches popup card.
pub const BRANCHES_POPUP_KEY_CONTEXT: &str = "KovaBranchesPopup";

gpui::actions!(
    kova_git,
    [
        /// Opens or closes the commit panel (`git.commit`, `Cmd+Shift+K` / `Ctrl+Shift+K`).
        ToggleCommitPanel,
        /// Closes the commit panel.
        CloseCommitPanel,
        /// Commits the staged changes with the typed message.
        CommitStaged,
        /// Opens or closes the Git Branches popup (`git.branches`).
        ToggleBranchesPopup,
        /// Closes the Git Branches popup.
        CloseBranchesPopup,
        /// Sends all Batch Review comments in the active worktree to its Herdr agent (`Cmd+Enter` / `Ctrl+Enter`).
        SendBatchReview,
    ]
);

/// Converts a single-stroke `kova_core` chord (`cmd+k`) to GPUI keystroke syntax (`cmd-k`).
#[must_use]
pub fn gpui_keystroke(chord: &KeyChord) -> Option<String> {
    match chord.steps() {
        [KeyStep::Stroke(stroke)] => Some(stroke.to_string().replace('+', "-")),
        _ => None,
    }
}

/// Returns the GPUI keystroke for `git.commit`, taken from the built-in `JetBrains`
/// preset of `platform` in `kova_core` (so the two never drift).
#[must_use]
pub fn commit_panel_keystroke(platform: Platform) -> String {
    jetbrains_keymap_layer_ref(platform)
        .chord_for_action(ids::GIT_COMMIT)
        .and_then(gpui_keystroke)
        .unwrap_or_else(|| match platform {
            Platform::MacOs => "shift-cmd-k".to_owned(),
            Platform::Linux => "ctrl-shift-k".to_owned(),
        })
}

/// Returns the GPUI keystroke for `git.branches`, taken from the built-in `JetBrains`
/// preset of `platform` in `kova_core`.
#[must_use]
pub fn branches_popup_keystroke(platform: Platform) -> String {
    jetbrains_keymap_layer_ref(platform)
        .chord_for_action(ids::GIT_BRANCHES)
        .and_then(gpui_keystroke)
        .unwrap_or_else(|| match platform {
            Platform::MacOs => "ctrl-v".to_owned(),
            Platform::Linux => "alt-`".to_owned(),
        })
}

/// Returns the default Git bindings for the host platform.
#[must_use]
pub fn default_key_bindings() -> Vec<KeyBinding> {
    let platform = Platform::current();
    let commit_key = if platform == Platform::MacOs {
        "cmd-enter"
    } else {
        "ctrl-enter"
    };
    vec![
        KeyBinding::new(
            &commit_panel_keystroke(platform),
            ToggleCommitPanel,
            Some(WORKSPACE_KEY_CONTEXT),
        ),
        KeyBinding::new(
            &branches_popup_keystroke(platform),
            ToggleBranchesPopup,
            Some(WORKSPACE_KEY_CONTEXT),
        ),
        KeyBinding::new("escape", CloseCommitPanel, Some(COMMIT_PANEL_KEY_CONTEXT)),
        KeyBinding::new(commit_key, CommitStaged, Some(COMMIT_PANEL_KEY_CONTEXT)),
        KeyBinding::new(
            "escape",
            CloseBranchesPopup,
            Some(BRANCHES_POPUP_KEY_CONTEXT),
        ),
        KeyBinding::new(commit_key, SendBatchReview, Some(DIFF_VIEWER_KEY_CONTEXT)),
    ]
}

/// Registers [`default_key_bindings`] on the application keymap.
pub fn bind_default_keys(cx: &mut App) {
    cx.bind_keys(default_key_bindings());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commit_panel_shortcut_mirrors_kova_core_preset() {
        assert_eq!(commit_panel_keystroke(Platform::MacOs), "shift-cmd-k");
        assert_eq!(commit_panel_keystroke(Platform::Linux), "ctrl-shift-k");
        assert_eq!(branches_popup_keystroke(Platform::MacOs), "ctrl-v");
        assert_eq!(branches_popup_keystroke(Platform::Linux), "alt-`");
    }

    #[test]
    fn converts_only_single_strokes() {
        let chord = KeyChord::parse("cmd+shift+k", Platform::MacOs).expect("valid chord");
        assert_eq!(gpui_keystroke(&chord).as_deref(), Some("shift-cmd-k"));
        let sequence = KeyChord::parse("ctrl+k ctrl+c", Platform::Linux).expect("valid chord");
        assert_eq!(gpui_keystroke(&sequence), None);
    }
}
