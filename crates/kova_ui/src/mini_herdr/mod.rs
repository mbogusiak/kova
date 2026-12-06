//! Headless Mini-Herdr right-panel domain (`KOVA-103`):
//! - ANSI SGR/OSC output parsing (`ansi`)
//! - `File:line[:col]` detection and physical worktree routing (`file_link`)
//! - Active-context `@project` / `@file` / `@db:source/table` completion (`mentions`)
//! - Per-worktree `Agent`/`Shell` tabs, launch menu, UI split, scroll persistence, and explicit
//!   human `Y/N` blocked prompt actions (`model`)

pub mod ansi;
pub mod file_link;
pub mod mentions;
pub mod model;

pub use ansi::{AnsiColor, AnsiLine, AnsiSpan, AnsiStyle, parse_ansi_output, strip_ansi_codes};
pub use file_link::{
    DetectedFileLink, FileLinkError, ResolvedFileLink, detect_file_links,
    resolve_file_line_in_worktree, resolve_path_and_line_in_worktree,
};
pub use mentions::{
    MentionCandidate, MentionContext, MentionDbSource, MentionKind, MentionResolutionError,
    MentionTrigger, ResolvedMention, apply_mention_completion, build_db_mention_sources,
    complete_mentions, extract_mentions_from_text, find_active_mention_trigger,
    resolve_mention_in_context,
};
pub use model::{
    BlockedDecision, BlockedPromptState, MentionPopupState, MiniHerdrHostCommand,
    MiniHerdrHostSink, MiniHerdrLaunchItem, MiniHerdrPaneId, MiniHerdrPaneState,
    MiniHerdrPanelModel, MiniHerdrSessionView, MiniHerdrSplitMode, MiniHerdrTabKind,
    MiniHerdrWorktreeState,
};
