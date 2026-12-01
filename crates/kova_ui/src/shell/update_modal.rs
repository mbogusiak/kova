//! Self-update modal and non-intrusive top banner (`KOVA-072`).
//!
//! Pure headless state machine ([`UpdateModalModel`], [`UpdateUiState`], [`UpdateHostCommand`])
//! with zero `kova_toolchain` / `reqwest` / `tokio` dependencies, paired with Aether-themed
//! GPUI renderers ([`render_update_modal`] and [`render_update_banner`]).

use std::rc::Rc;
use std::sync::Arc;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, ClickEvent, Context, Div, FontWeight, InteractiveElement as _, MouseButton,
    MouseDownEvent, ParentElement as _, SharedString, Stateful, StatefulInteractiveElement as _,
    Styled as _, Window, div, px,
};
use kova_theme::PluginVariant;

use super::WorkspaceShell;
use crate::controls::{Badge, Button, ControlPalette};
use crate::theme::{KovaTheme, hsla_from_rgba};

const MODAL_WIDTH_PX: f32 = 460.0;
const PROGRESS_BAR_HEIGHT_PX: f32 = 6.0;

/// Host-level self-update command emitted by [`crate::WorkspaceShell`] to `kova_app`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateHostCommand {
    /// Fetch `latest.json` and check whether a newer release exists.
    CheckNow {
        /// `true` for user-initiated checks (`Kova → Check for Updates…`), `false` for silent startup auto-checks.
        interactive: bool,
    },
    /// Download, SHA-256 verify, extract, and atomically install the available update.
    StartInstall,
    /// Cancel an in-flight check or download.
    Cancel,
    /// Relaunch the newly installed `.app` bundle or binary and quit the current process.
    RestartToUpdate,
}

/// Callback delivering [`UpdateHostCommand`]s to the application host (`kova_app`).
pub type UpdateHostSink = Arc<dyn Fn(UpdateHostCommand) + Send + Sync>;

/// Classification of self-update failures surfaced in the UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateFailureKind {
    /// Network, DNS, TLS, or HTTP error fetching the manifest or archive.
    Network,
    /// Mandatory SHA-256 digest mismatch (archive deleted before extraction).
    ChecksumMismatch,
    /// Target directory is read-only or owned by another user.
    PermissionDenied,
    /// Host OS or architecture has no published self-update artifacts.
    UnsupportedPlatform,
    /// Any other manifest, extraction, swap, or relaunch failure.
    Other,
}

/// Headless UI state of the self-updater pushed from `kova_app`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum UpdateUiState {
    /// No check or update is currently active.
    #[default]
    Idle,
    /// Fetching and validating `latest.json`.
    Checking,
    /// Running version is already equal to or newer than `latest`.
    UpToDate {
        /// Running `SemVer` string.
        current: String,
        /// Published `SemVer` string.
        latest: String,
    },
    /// A newer release is available for download and installation.
    Available {
        /// Running `SemVer` string.
        current: String,
        /// Available `SemVer` string.
        latest: String,
        /// Optional release timestamp from `latest.json`.
        release_date: Option<String>,
        /// Selected platform archive filename.
        artifact_name: String,
        /// Declared archive byte size.
        artifact_size: u64,
        /// Truncated SHA-256 prefix for display.
        sha256_prefix: String,
    },
    /// Streaming archive download into `~/.cache/kova/updates/`.
    Downloading {
        /// Version being downloaded.
        version: String,
        /// Cumulative bytes received so far.
        downloaded_bytes: u64,
        /// Total expected archive bytes, if known.
        total_bytes: Option<u64>,
    },
    /// Running mandatory streaming SHA-256 verification.
    Verifying {
        /// Version being verified.
        version: String,
    },
    /// Extracting verified archive and performing atomic filesystem swap.
    Installing {
        /// Version being installed.
        version: String,
    },
    /// Atomic swap completed; restarting launches the new version.
    ReadyToRestart {
        /// Installed version ready to launch.
        version: String,
    },
    /// An update check, verification, install, or relaunch failed.
    Failed {
        /// Failure category.
        kind: UpdateFailureKind,
        /// Primary user-facing error summary.
        message: String,
        /// Optional technical detail or remediation hint.
        detail: Option<String>,
    },
}

/// Action button inside the Update modal dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateModalButton {
    /// Start downloading and installing the available update.
    UpdateNow,
    /// Trigger a new update check (`Check Now`, `Check Again`, or `Retry`).
    CheckAgain,
    /// Relaunch into the newly installed version.
    RestartToUpdate,
    /// Minimize an active check/download/install into the compact top banner.
    Hide,
    /// Cancel an in-flight check or download.
    Cancel,
    /// Close the modal dialog (`Close` or `Later`).
    Close,
}

impl UpdateModalButton {
    /// Stable GPUI element identifier for this button.
    #[must_use]
    pub const fn element_id(self) -> &'static str {
        match self {
            Self::UpdateNow => "update-modal-update-now",
            Self::CheckAgain => "update-modal-check-again",
            Self::RestartToUpdate => "update-modal-restart",
            Self::Hide => "update-modal-hide",
            Self::Cancel => "update-modal-cancel",
            Self::Close => "update-modal-close",
        }
    }

    /// Context-aware caption shown on this button for `state`.
    #[must_use]
    pub const fn label_for(self, state: &UpdateUiState) -> &'static str {
        match self {
            Self::UpdateNow => "Update Now",
            Self::CheckAgain => match state {
                UpdateUiState::Idle => "Check Now",
                UpdateUiState::Failed { .. } => "Retry",
                _ => "Check Again",
            },
            Self::RestartToUpdate => "Restart to Update",
            Self::Hide => "Hide",
            Self::Cancel => "Cancel",
            Self::Close => match state {
                UpdateUiState::Available { .. } | UpdateUiState::ReadyToRestart { .. } => "Later",
                _ => "Close",
            },
        }
    }
}

/// Action triggered from the non-intrusive top Update banner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateBannerAction {
    /// Start downloading and installing the available update.
    UpdateNow,
    /// Open the centered Update modal for full progress/details.
    Details,
    /// Dismiss the banner for the current session.
    Dismiss,
    /// Relaunch into the newly installed version.
    RestartToUpdate,
}

/// Result of feeding one key to [`UpdateModalModel::handle_key`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateKeyOutcome {
    /// Focus moved between dialog buttons.
    Consumed,
    /// `Enter` activated an enabled button.
    Activate(UpdateModalButton),
    /// `Escape` requested closing or hiding the modal.
    Close,
    /// Key has no special binding in the dialog (still swallowed by the modal).
    Ignored,
}

const IDLE_BUTTONS: &[UpdateModalButton] =
    &[UpdateModalButton::CheckAgain, UpdateModalButton::Close];
const CHECKING_BUTTONS: &[UpdateModalButton] =
    &[UpdateModalButton::Hide, UpdateModalButton::Cancel];
const UP_TO_DATE_BUTTONS: &[UpdateModalButton] =
    &[UpdateModalButton::CheckAgain, UpdateModalButton::Close];
const AVAILABLE_BUTTONS: &[UpdateModalButton] =
    &[UpdateModalButton::UpdateNow, UpdateModalButton::Close];
const IN_PROGRESS_BUTTONS: &[UpdateModalButton] =
    &[UpdateModalButton::Hide, UpdateModalButton::Cancel];
const RESTART_BUTTONS: &[UpdateModalButton] =
    &[UpdateModalButton::RestartToUpdate, UpdateModalButton::Close];
const FAILED_RETRY_BUTTONS: &[UpdateModalButton] =
    &[UpdateModalButton::CheckAgain, UpdateModalButton::Close];
const FAILED_CLOSE_ONLY_BUTTONS: &[UpdateModalButton] = &[UpdateModalButton::Close];

/// Headless state machine for the self-update modal and top banner.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UpdateModalModel {
    state: UpdateUiState,
    modal_open: bool,
    banner_dismissed: bool,
    focused_index: usize,
    has_unsaved_edits: bool,
}

impl UpdateModalModel {
    /// Creates an idle [`UpdateModalModel`] with modal closed.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Current self-update state.
    #[must_use]
    pub const fn state(&self) -> &UpdateUiState {
        &self.state
    }

    /// Whether the centered Update modal is currently visible.
    #[must_use]
    pub const fn is_modal_open(&self) -> bool {
        self.modal_open
    }

    /// Whether the user dismissed the top banner for this session.
    #[must_use]
    pub const fn is_banner_dismissed(&self) -> bool {
        self.banner_dismissed
    }

    /// Whether any open editor buffer has unsaved edits.
    #[must_use]
    pub const fn has_unsaved_edits(&self) -> bool {
        self.has_unsaved_edits
    }

    /// Updates whether the workspace has unsaved edits (surfaced on `ReadyToRestart`).
    pub const fn set_has_unsaved_edits(&mut self, dirty: bool) {
        self.has_unsaved_edits = dirty;
    }

    /// Opens the centered Update modal and ensures button focus is valid.
    pub fn open_modal(&mut self) {
        self.modal_open = true;
        self.ensure_valid_focus();
    }

    /// Closes the centered Update modal (preserving banner visibility/dismissal).
    pub const fn close_modal(&mut self) {
        self.modal_open = false;
    }

    /// Minimizes the modal to the compact top banner (`Hide` during active operations).
    pub const fn hide_modal(&mut self) {
        self.modal_open = false;
        self.banner_dismissed = false;
    }

    /// Dismisses the top banner for the current session.
    pub const fn dismiss_banner(&mut self) {
        self.banner_dismissed = true;
    }

    /// Whether the non-intrusive top banner should be rendered below the titlebar.
    #[must_use]
    pub const fn should_show_banner(&self) -> bool {
        !self.modal_open
            && !self.banner_dismissed
            && matches!(
                self.state,
                UpdateUiState::Available { .. }
                    | UpdateUiState::Downloading { .. }
                    | UpdateUiState::Verifying { .. }
                    | UpdateUiState::Installing { .. }
                    | UpdateUiState::ReadyToRestart { .. }
            )
    }

    /// Applies a new [`UpdateUiState`] delivered by the host controller.
    pub fn apply_state(&mut self, next: UpdateUiState) {
        let same_variant = std::mem::discriminant(&self.state) == std::mem::discriminant(&next);
        match &next {
            UpdateUiState::Downloading { .. }
            | UpdateUiState::Verifying { .. }
            | UpdateUiState::Installing { .. } => {
                self.banner_dismissed = false;
            }
            UpdateUiState::Available { latest, .. } => {
                let same_version = matches!(
                    &self.state,
                    UpdateUiState::Available { latest: prev, .. } if prev == latest
                );
                if !same_version {
                    self.banner_dismissed = false;
                }
            }
            UpdateUiState::ReadyToRestart { version } => {
                let same_version = matches!(
                    &self.state,
                    UpdateUiState::ReadyToRestart { version: prev } if prev == version
                );
                if !same_version {
                    self.banner_dismissed = false;
                }
            }
            _ => {}
        }
        self.state = next;
        if !same_variant {
            self.focused_index = 0;
        }
        self.ensure_valid_focus();
    }

    /// Ordered button list for the current [`UpdateUiState`].
    #[must_use]
    pub const fn buttons(&self) -> &'static [UpdateModalButton] {
        match &self.state {
            UpdateUiState::Idle => IDLE_BUTTONS,
            UpdateUiState::Checking => CHECKING_BUTTONS,
            UpdateUiState::UpToDate { .. } => UP_TO_DATE_BUTTONS,
            UpdateUiState::Available { .. } => AVAILABLE_BUTTONS,
            UpdateUiState::Downloading { .. }
            | UpdateUiState::Verifying { .. }
            | UpdateUiState::Installing { .. } => IN_PROGRESS_BUTTONS,
            UpdateUiState::ReadyToRestart { .. } => RESTART_BUTTONS,
            UpdateUiState::Failed {
                kind: UpdateFailureKind::UnsupportedPlatform,
                ..
            } => FAILED_CLOSE_ONLY_BUTTONS,
            UpdateUiState::Failed { .. } => FAILED_RETRY_BUTTONS,
        }
    }

    /// Currently focused button in the modal.
    #[must_use]
    pub fn focused_button(&self) -> UpdateModalButton {
        let buttons = self.buttons();
        buttons[self.focused_index.min(buttons.len() - 1)]
    }

    /// Whether `button` can currently be activated.
    #[must_use]
    pub const fn is_button_enabled(&self, button: UpdateModalButton) -> bool {
        !matches!(
            (&self.state, button),
            (
                UpdateUiState::Installing { .. },
                UpdateModalButton::Cancel | UpdateModalButton::UpdateNow
            )
        )
    }

    /// Handles one keystroke (`escape`, `tab`, `left`, `right`, `up`, `down`, `enter`).
    pub fn handle_key(&mut self, key: &str, shift: bool) -> UpdateKeyOutcome {
        match key {
            "escape" => UpdateKeyOutcome::Close,
            "tab" => {
                self.cycle_focus(!shift);
                UpdateKeyOutcome::Consumed
            }
            "right" | "down" => {
                self.cycle_focus(true);
                UpdateKeyOutcome::Consumed
            }
            "left" | "up" => {
                self.cycle_focus(false);
                UpdateKeyOutcome::Consumed
            }
            "enter" => {
                let button = self.focused_button();
                if self.is_button_enabled(button) {
                    UpdateKeyOutcome::Activate(button)
                } else {
                    UpdateKeyOutcome::Ignored
                }
            }
            _ => UpdateKeyOutcome::Ignored,
        }
    }

    /// Download/install progress fraction in `0.0..=1.0`, when measurable.
    #[must_use]
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        reason = "archive sizes <= 512 MiB fit losslessly in f64 and 0.0..=1.0 fraction fits in f32 for progress bar"
    )]
    pub fn progress_fraction(&self) -> Option<f32> {
        match &self.state {
            UpdateUiState::Downloading {
                downloaded_bytes,
                total_bytes: Some(total),
                ..
            } if *total > 0 => {
                let frac = (*downloaded_bytes as f64 / *total as f64).clamp(0.0, 1.0);
                Some(frac as f32)
            }
            UpdateUiState::Verifying { .. }
            | UpdateUiState::Installing { .. }
            | UpdateUiState::ReadyToRestart { .. } => Some(1.0),
            _ => None,
        }
    }

    /// Integer completion percentage (`0..=100`), when measurable.
    #[must_use]
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "fraction is clamped to 0.0..=1.0 before scaling to 0..=100"
    )]
    pub fn progress_percent(&self) -> Option<u8> {
        self.progress_fraction()
            .map(|frac| (frac * 100.0).round().clamp(0.0, 100.0) as u8)
    }

    /// Human-readable one-line summary shown in the top banner.
    #[must_use]
    pub fn banner_summary(&self) -> Option<String> {
        match &self.state {
            UpdateUiState::Available { latest, .. } => Some(format!("Kova v{latest} is available")),
            UpdateUiState::Downloading {
                version,
                downloaded_bytes,
                total_bytes,
            } => {
                let downloaded = format_bytes(*downloaded_bytes);
                if let Some(total) = total_bytes {
                    let pct = self.progress_percent().unwrap_or(0);
                    Some(format!(
                        "Downloading Kova v{version}… {pct}% ({downloaded} / {})",
                        format_bytes(*total)
                    ))
                } else {
                    Some(format!("Downloading Kova v{version}… ({downloaded})"))
                }
            }
            UpdateUiState::Verifying { version } => {
                Some(format!("Verifying SHA-256 for Kova v{version}…"))
            }
            UpdateUiState::Installing { version } => Some(format!("Installing Kova v{version}…")),
            UpdateUiState::ReadyToRestart { version } => Some(format!("Kova v{version} is ready")),
            UpdateUiState::Idle
            | UpdateUiState::Checking
            | UpdateUiState::UpToDate { .. }
            | UpdateUiState::Failed { .. } => None,
        }
    }

    fn ensure_valid_focus(&mut self) {
        let buttons = self.buttons();
        if self.focused_index >= buttons.len()
            || !self.is_button_enabled(buttons[self.focused_index])
        {
            self.focused_index = buttons
                .iter()
                .position(|b| self.is_button_enabled(*b))
                .unwrap_or(0);
        }
    }

    fn cycle_focus(&mut self, forward: bool) {
        let buttons = self.buttons();
        let len = buttons.len();
        if len == 0 {
            return;
        }
        for step in 1..=len {
            let next = if forward {
                (self.focused_index + step) % len
            } else {
                (self.focused_index + len - (step % len)) % len
            };
            if self.is_button_enabled(buttons[next]) {
                self.focused_index = next;
                return;
            }
        }
    }
}

/// Formats a byte count into human-readable binary/decimal units (`B`, `KB`, `MB`).
#[must_use]
#[allow(
    clippy::cast_precision_loss,
    reason = "human-readable display formatting of file sizes"
)]
pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if (bytes as f64) < MB {
        format!("{:.1} KB", bytes as f64 / KB)
    } else {
        format!("{:.1} MB", bytes as f64 / MB)
    }
}

/// Callback invoked when a button inside [`UpdateModalModel`] is clicked.
pub(super) type UpdateModalActionCallback = Rc<dyn Fn(UpdateModalButton, &mut Window, &mut App)>;

/// Callback invoked when the modal backdrop is clicked.
pub(super) type UpdateModalCloseCallback = Rc<dyn Fn(&mut Window, &mut App)>;

/// Callback invoked when a control in the top Update banner is clicked.
pub(super) type UpdateBannerCallback = Rc<dyn Fn(UpdateBannerAction, &mut Window, &mut App)>;

/// Renders the non-intrusive top Update banner below the titlebar.
#[must_use]
#[allow(
    clippy::too_many_lines,
    reason = "declarative banner layout across Available, Downloading/Installing, and ReadyToRestart variants"
)]
pub(super) fn render_update_banner(
    model: &UpdateModalModel,
    theme: &KovaTheme,
    on_action: &UpdateBannerCallback,
) -> Option<Stateful<Div>> {
    if !model.should_show_banner() {
        return None;
    }
    let summary = model.banner_summary()?;
    let cp = ControlPalette::from_theme(theme);
    let accent = match model.state() {
        UpdateUiState::ReadyToRestart { .. } => cp.primary,
        _ => cp.accent,
    };

    let mut bar = div()
        .id("update-banner")
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .px(px(12.0))
        .py(px(6.0))
        .rounded(px(8.0))
        .border_1()
        .border_color(accent.border)
        .bg(accent.subtle_bg)
        .text_color(accent.subtle_fg)
        .text_size(px(12.0));

    let mut left = div()
        .flex_1()
        .min_w(px(0.0))
        .flex()
        .items_center()
        .gap(px(10.0))
        .child(
            Badge::new(
                match model.state() {
                    UpdateUiState::ReadyToRestart { .. } => "Ready",
                    UpdateUiState::Downloading { .. }
                    | UpdateUiState::Verifying { .. }
                    | UpdateUiState::Installing { .. } => "Updating",
                    _ => "Update",
                },
                match model.state() {
                    UpdateUiState::ReadyToRestart { .. } => PluginVariant::Primary,
                    _ => PluginVariant::Accent,
                },
            )
            .render(&cp),
        )
        .child(
            div()
                .overflow_hidden()
                .whitespace_nowrap()
                .font_weight(FontWeight::MEDIUM)
                .child(summary),
        );

    if let Some(frac) = model.progress_fraction()
        && matches!(
            model.state(),
            UpdateUiState::Downloading { .. }
                | UpdateUiState::Verifying { .. }
                | UpdateUiState::Installing { .. }
        )
    {
        left = left.child(render_progress_bar(frac, 120.0, &cp));
    }

    let mut right = div().flex_none().flex().items_center().gap(px(6.0));
    match model.state() {
        UpdateUiState::Available { .. } => {
            let cb_update = Rc::clone(on_action);
            let cb_details = Rc::clone(on_action);
            let cb_dismiss = Rc::clone(on_action);
            right = right
                .child(
                    Button::new("Update Now", PluginVariant::Primary)
                        .render("update-banner-update-now", &cp)
                        .on_click(move |_: &ClickEvent, window, cx| {
                            cb_update(UpdateBannerAction::UpdateNow, window, cx);
                        }),
                )
                .child(
                    Button::ghost("Details…", PluginVariant::Muted)
                        .render("update-banner-details", &cp)
                        .on_click(move |_: &ClickEvent, window, cx| {
                            cb_details(UpdateBannerAction::Details, window, cx);
                        }),
                )
                .child(
                    Button::ghost("×", PluginVariant::Muted)
                        .render("update-banner-dismiss", &cp)
                        .on_click(move |_: &ClickEvent, window, cx| {
                            cb_dismiss(UpdateBannerAction::Dismiss, window, cx);
                        }),
                );
        }
        UpdateUiState::Downloading { .. }
        | UpdateUiState::Verifying { .. }
        | UpdateUiState::Installing { .. } => {
            let cb_details = Rc::clone(on_action);
            right = right.child(
                Button::ghost("Details…", PluginVariant::Muted)
                    .render("update-banner-details", &cp)
                    .on_click(move |_: &ClickEvent, window, cx| {
                        cb_details(UpdateBannerAction::Details, window, cx);
                    }),
            );
        }
        UpdateUiState::ReadyToRestart { .. } => {
            let cb_restart = Rc::clone(on_action);
            let cb_dismiss = Rc::clone(on_action);
            right = right
                .child(
                    Button::new("Restart to Update", PluginVariant::Primary)
                        .render("update-banner-restart", &cp)
                        .on_click(move |_: &ClickEvent, window, cx| {
                            cb_restart(UpdateBannerAction::RestartToUpdate, window, cx);
                        }),
                )
                .child(
                    Button::ghost("Later", PluginVariant::Muted)
                        .render("update-banner-later", &cp)
                        .on_click(move |_: &ClickEvent, window, cx| {
                            cb_dismiss(UpdateBannerAction::Dismiss, window, cx);
                        }),
                );
        }
        _ => {}
    }

    bar = bar.child(left).child(right);
    Some(bar)
}

/// Renders [`UpdateModalModel`] as a centered GPUI modal overlay matching `OpenProjectModal`.
#[must_use]
#[allow(
    clippy::too_many_lines,
    reason = "declarative modal layout; keeping header, status body, progress, warnings, and footer together is clearer"
)]
pub(super) fn render_update_modal(
    model: &UpdateModalModel,
    theme: &KovaTheme,
    on_action: &UpdateModalActionCallback,
    on_close: UpdateModalCloseCallback,
) -> Stateful<Div> {
    let cp = ControlPalette::from_theme(theme);
    let elevated = hsla_from_rgba(theme.surfaces().elevated);
    let border_strong = hsla_from_rgba(theme.borders().island);
    let border_subtle = hsla_from_rgba(theme.borders().subtle);
    let mut backdrop = hsla_from_rgba(theme.surfaces().overlay);
    backdrop.a = backdrop.a.min(0.55);

    let (title, subtitle) = modal_header(model.state());

    let mut card = div()
        .id("update-modal-card")
        .w(px(MODAL_WIDTH_PX))
        .max_w_full()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .p(px(16.0))
        .rounded(px(10.0))
        .border_1()
        .border_color(border_strong)
        .bg(elevated)
        .shadow_lg()
        .occlude()
        .on_mouse_down(MouseButton::Left, |_: &MouseDownEvent, _, cx| {
            cx.stop_propagation();
        })
        .on_click(|_: &ClickEvent, _, cx| cx.stop_propagation())
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(
                    div()
                        .text_size(px(14.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(cp.text)
                        .child(title),
                )
                .child(
                    div()
                        .text_size(px(12.5))
                        .text_color(cp.text_secondary)
                        .child(subtitle),
                ),
        );

    match model.state() {
        UpdateUiState::Available {
            current,
            latest,
            release_date,
            artifact_name,
            artifact_size,
            sha256_prefix,
        } => {
            let mut details = div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .p(px(10.0))
                .rounded(px(6.0))
                .border_1()
                .border_color(border_subtle)
                .bg(cp.input)
                .text_size(px(11.5))
                .text_color(cp.text_secondary)
                .child(format!("Installed: v{current}  →  Available: v{latest}"))
                .child(format!(
                    "Package: {artifact_name} ({})",
                    format_bytes(*artifact_size)
                ))
                .child(format!("SHA-256: {sha256_prefix}…"));
            if let Some(date) = release_date {
                details = details.child(format!("Published: {date}"));
            }
            card = card.child(details);
        }
        UpdateUiState::Downloading {
            downloaded_bytes,
            total_bytes,
            ..
        } => {
            let progress_text = match (total_bytes, model.progress_percent()) {
                (Some(total), Some(pct)) => format!(
                    "{pct}% — {} of {}",
                    format_bytes(*downloaded_bytes),
                    format_bytes(*total)
                ),
                _ => format!("{} downloaded", format_bytes(*downloaded_bytes)),
            };
            let frac = model.progress_fraction().unwrap_or(0.0);
            card = card.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(render_progress_bar(frac, MODAL_WIDTH_PX - 32.0, &cp))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(cp.text_secondary)
                            .child(progress_text),
                    ),
            );
        }
        UpdateUiState::Verifying { .. } | UpdateUiState::Installing { .. } => {
            card = card.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(render_progress_bar(1.0, MODAL_WIDTH_PX - 32.0, &cp))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(cp.primary.subtle_fg)
                            .child(
                                if matches!(model.state(), UpdateUiState::Verifying { .. }) {
                                    "Verifying archive SHA-256 checksum…"
                                } else {
                                    "Replacing installation atomically…"
                                },
                            ),
                    ),
            );
        }
        UpdateUiState::ReadyToRestart { .. } if model.has_unsaved_edits() => {
            card = card.child(
                div()
                    .px(px(8.0))
                    .py(px(6.0))
                    .rounded(px(5.0))
                    .border_1()
                    .border_color(cp.warning.border)
                    .bg(cp.warning.subtle_bg)
                    .text_size(px(11.5))
                    .text_color(cp.warning.subtle_fg)
                    .child("You have unsaved changes. Save before restarting."),
            );
        }
        UpdateUiState::Failed {
            kind,
            message,
            detail,
        } => {
            let badge_label = match kind {
                UpdateFailureKind::Network => "Network",
                UpdateFailureKind::ChecksumMismatch => "Checksum Mismatch",
                UpdateFailureKind::PermissionDenied => "Permission Denied",
                UpdateFailureKind::UnsupportedPlatform => "Unsupported Platform",
                UpdateFailureKind::Other => "Update Error",
            };
            let mut box_el = div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .px(px(10.0))
                .py(px(8.0))
                .rounded(px(6.0))
                .border_1()
                .border_color(cp.danger.border)
                .bg(cp.danger.subtle_bg)
                .text_size(px(11.5))
                .text_color(cp.danger.subtle_fg)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .child(Badge::new(badge_label, PluginVariant::Error).render(&cp))
                        .child(div().font_weight(FontWeight::MEDIUM).child(message.clone())),
                );
            if let Some(detail_text) = detail {
                box_el = box_el.child(
                    div()
                        .text_size(px(11.0))
                        .text_color(cp.text_secondary)
                        .child(detail_text.clone()),
                );
            }
            card = card.child(box_el);
        }
        _ => {}
    }

    let focused = model.focused_button();
    let mut actions = div().flex().items_center().justify_end().gap(px(6.0));
    for &button in model.buttons() {
        let enabled = model.is_button_enabled(button);
        let is_focused = button == focused;
        let label: SharedString = button.label_for(model.state()).into();
        let btn_widget = match button {
            UpdateModalButton::UpdateNow
            | UpdateModalButton::RestartToUpdate
            | UpdateModalButton::CheckAgain => Button::new(
                label,
                if enabled {
                    PluginVariant::Primary
                } else {
                    PluginVariant::Muted
                },
            ),
            UpdateModalButton::Hide => Button::new(label, PluginVariant::Muted),
            UpdateModalButton::Cancel | UpdateModalButton::Close => {
                Button::ghost(label, PluginVariant::Muted)
            }
        };
        let action_cb = Rc::clone(on_action);
        let btn_el = btn_widget
            .render(button.element_id(), &cp)
            .when(!enabled, |el| el.opacity(0.45).cursor_default())
            .when(enabled, move |el| {
                el.on_click(move |_: &ClickEvent, window, cx| action_cb(button, window, cx))
            });

        actions = actions.child(
            div()
                .p(px(2.0))
                .rounded(px(7.0))
                .border_1()
                .border_color(if is_focused && enabled {
                    cp.focus
                } else {
                    gpui::transparent_black()
                })
                .child(btn_el),
        );
    }
    card = card.child(actions);

    div()
        .id("update-modal-overlay")
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .occlude()
        .flex()
        .items_center()
        .justify_center()
        .bg(backdrop)
        .child(
            div()
                .id("update-modal-backdrop")
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .on_mouse_down(MouseButton::Left, move |_: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    on_close(window, cx);
                }),
        )
        .child(card)
}

fn render_progress_bar(fraction: f32, width_px: f32, cp: &ControlPalette) -> Div {
    let clamped = fraction.clamp(0.0, 1.0);
    let fill_px = (width_px * clamped).max(if clamped > 0.0 { 4.0 } else { 0.0 });
    div()
        .w(px(width_px))
        .h(px(PROGRESS_BAR_HEIGHT_PX))
        .rounded(px(PROGRESS_BAR_HEIGHT_PX / 2.0))
        .bg(cp.input)
        .border_1()
        .border_color(cp.border)
        .overflow_hidden()
        .child(
            div()
                .w(px(fill_px))
                .h_full()
                .rounded(px(PROGRESS_BAR_HEIGHT_PX / 2.0))
                .bg(cp.primary.background),
        )
}

fn modal_header(state: &UpdateUiState) -> (&'static str, String) {
    match state {
        UpdateUiState::Idle => (
            "Software Update",
            "Check for a newer release of Kova.".to_owned(),
        ),
        UpdateUiState::Checking => (
            "Checking for Updates…",
            "Fetching release metadata from Cloudflare R2…".to_owned(),
        ),
        UpdateUiState::UpToDate { current, latest } => (
            "Kova is Up to Date",
            format!("You are running Kova v{current} (latest published: v{latest})."),
        ),
        UpdateUiState::Available { latest, .. } => (
            "Update Available",
            format!("Kova v{latest} is ready to download and install."),
        ),
        UpdateUiState::Downloading { version, .. } => (
            "Downloading Update",
            format!("Downloading Kova v{version}…"),
        ),
        UpdateUiState::Verifying { version } => (
            "Verifying Update",
            format!("Checking SHA-256 integrity for Kova v{version}…"),
        ),
        UpdateUiState::Installing { version } => {
            ("Installing Update", format!("Installing Kova v{version}…"))
        }
        UpdateUiState::ReadyToRestart { version } => (
            "Update Ready",
            format!("Kova v{version} has been installed. Restart Kova to launch it."),
        ),
        UpdateUiState::Failed { .. } => (
            "Update Failed",
            "Could not complete the automatic update.".to_owned(),
        ),
    }
}

impl WorkspaceShell {
    /// Installs the host callback handling [`UpdateHostCommand`]s (`KOVA-072`).
    pub fn set_update_host_sink(&mut self, sink: UpdateHostSink) {
        self.update_host_sink = Some(sink);
    }

    /// Headless self-update modal & banner state.
    #[must_use]
    pub const fn update_modal(&self) -> &UpdateModalModel {
        &self.update_modal
    }

    /// Applies a new [`UpdateUiState`] from the host controller, optionally opening the modal.
    pub fn apply_update_state(
        &mut self,
        state: UpdateUiState,
        open_modal: bool,
        cx: &mut Context<'_, Self>,
    ) {
        let dirty = !self.dirty_document_keys().is_empty();
        self.update_modal.set_has_unsaved_edits(dirty);
        self.update_modal.apply_state(state);
        if open_modal {
            self.update_modal.open_modal();
            self.close_completion_popup(cx);
            self.ex_line = None;
            self.keymap.reset();
            self.chord_hint = None;
        }
        cx.notify();
    }

    /// Opens the centered Update modal on this window.
    pub fn open_update_modal(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let dirty = !self.dirty_document_keys().is_empty();
        self.update_modal.set_has_unsaved_edits(dirty);
        self.update_modal.open_modal();
        self.close_completion_popup(cx);
        self.ex_line = None;
        self.keymap.reset();
        self.chord_hint = None;
        window.focus(&self.focus_handle);
        cx.notify();
    }

    /// Triggers an interactive update check from the menu or Search Everywhere.
    pub fn trigger_check_for_updates(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.open_update_modal(window, cx);
        self.emit_update_host(UpdateHostCommand::CheckNow { interactive: true });
    }

    pub(super) fn emit_update_host(&self, command: UpdateHostCommand) {
        if let Some(sink) = &self.update_host_sink {
            sink(command);
        }
    }

    pub(super) fn handle_update_modal_key(
        &mut self,
        keystroke: &gpui::Keystroke,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        if !self.update_modal.is_modal_open() {
            return false;
        }
        let mods = &keystroke.modifiers;
        if mods.control || mods.platform || mods.alt {
            return true;
        }
        match self.update_modal.handle_key(&keystroke.key, mods.shift) {
            UpdateKeyOutcome::Close => {
                self.close_update_modal(window, cx);
            }
            UpdateKeyOutcome::Activate(button) => {
                self.activate_update_modal_button(button, window, cx);
            }
            UpdateKeyOutcome::Consumed => {
                cx.notify();
            }
            UpdateKeyOutcome::Ignored => {}
        }
        true
    }

    pub(super) fn close_update_modal(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if !self.update_modal.is_modal_open() {
            return;
        }
        self.update_modal.close_modal();
        self.focus_active_editor(window, cx);
        cx.notify();
    }

    pub(super) fn activate_update_modal_button(
        &mut self,
        button: UpdateModalButton,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if !self.update_modal.is_button_enabled(button) {
            return;
        }
        match button {
            UpdateModalButton::CheckAgain => {
                self.emit_update_host(UpdateHostCommand::CheckNow { interactive: true });
            }
            UpdateModalButton::UpdateNow => {
                self.emit_update_host(UpdateHostCommand::StartInstall);
            }
            UpdateModalButton::Cancel => {
                self.emit_update_host(UpdateHostCommand::Cancel);
                self.close_update_modal(window, cx);
            }
            UpdateModalButton::Hide => {
                self.update_modal.hide_modal();
                self.focus_active_editor(window, cx);
                cx.notify();
            }
            UpdateModalButton::Close => {
                self.close_update_modal(window, cx);
            }
            UpdateModalButton::RestartToUpdate => {
                let dirty = !self.dirty_document_keys().is_empty();
                self.update_modal.set_has_unsaved_edits(dirty);
                self.emit_update_host(UpdateHostCommand::RestartToUpdate);
            }
        }
    }

    pub(super) fn activate_update_banner_action(
        &mut self,
        action: UpdateBannerAction,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        match action {
            UpdateBannerAction::UpdateNow => {
                self.open_update_modal(window, cx);
                self.emit_update_host(UpdateHostCommand::StartInstall);
            }
            UpdateBannerAction::Details => {
                self.open_update_modal(window, cx);
            }
            UpdateBannerAction::Dismiss => {
                self.update_modal.dismiss_banner();
                cx.notify();
            }
            UpdateBannerAction::RestartToUpdate => {
                let dirty = !self.dirty_document_keys().is_empty();
                self.update_modal.set_has_unsaved_edits(dirty);
                self.emit_update_host(UpdateHostCommand::RestartToUpdate);
            }
        }
    }

    pub(super) fn render_update_banner_view(
        &self,
        cx: &Context<'_, Self>,
    ) -> Option<Stateful<Div>> {
        let listener = cx.listener(|this, action: &UpdateBannerAction, window, cx| {
            this.activate_update_banner_action(*action, window, cx);
        });
        let on_action: UpdateBannerCallback =
            Rc::new(move |action, window, cx| listener(&action, window, cx));
        render_update_banner(&self.update_modal, cx.global::<KovaTheme>(), &on_action)
    }

    pub(super) fn render_update_overlay(&self, cx: &Context<'_, Self>) -> Option<Stateful<Div>> {
        if !self.update_modal.is_modal_open() {
            return None;
        }
        let action_listener = cx.listener(|this, button: &UpdateModalButton, window, cx| {
            this.activate_update_modal_button(*button, window, cx);
        });
        let close_listener = cx.listener(|this, (): &(), window, cx| {
            this.close_update_modal(window, cx);
        });
        let on_action: UpdateModalActionCallback =
            Rc::new(move |button, window, cx| action_listener(&button, window, cx));
        let on_close: UpdateModalCloseCallback =
            Rc::new(move |window, cx| close_listener(&(), window, cx));
        Some(render_update_modal(
            &self.update_modal,
            cx.global::<KovaTheme>(),
            &on_action,
            on_close,
        ))
    }
}
