//! Intent-first `config.toml` modal with edit, syntax/semantic/secret validation, atomic save,
//! reload, and rollback (`KOVA-114`).
//!
//! Reuses [`kova_config::SettingsDocument`] and integrates with [`super::SettingsView`] without
//! duplicating the Settings surface.

use std::path::{Path, PathBuf};

use gpui::{
    Div, FontWeight, InteractiveElement as _, ParentElement as _, Stateful, Styled as _, div, px,
};
use kova_config::{ConfigError, KovaSettings, SettingUpdate, SettingsDocument};

use crate::controls::ControlPalette;
use crate::theme::{KovaTheme, hsla_from_rgba};

/// Category of an inline validation or persistence error shown in [`ConfigTomlModal`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigModalErrorKind {
    /// TOML syntax error (`ConfigError::ParseToml`).
    Syntax,
    /// Schema/type mismatch (`ConfigError::Deserialize` or `ConfigError::InvalidPath`).
    Schema,
    /// Semantic constraint or secret-policy violation (`ConfigError::Validation`).
    Semantic,
    /// Filesystem atomic-write or reload failure (`ConfigError::Io`).
    Io,
}

/// Inline error displayed inside [`ConfigTomlModal`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigModalError {
    /// Classification of the error.
    pub kind: ConfigModalErrorKind,
    /// Optional dotted field name associated with the error.
    pub field: Option<String>,
    /// Human-readable inline error message.
    pub message: String,
}

impl ConfigModalError {
    /// Converts a [`ConfigError`] into an inline [`ConfigModalError`].
    #[must_use]
    pub fn from_config_error(err: &ConfigError) -> Self {
        match err {
            ConfigError::ParseToml { message } => Self {
                kind: ConfigModalErrorKind::Syntax,
                field: None,
                message: format!("TOML syntax error: {message}"),
            },
            ConfigError::Deserialize { message } => Self {
                kind: ConfigModalErrorKind::Schema,
                field: None,
                message: format!("Invalid config value: {message}"),
            },
            ConfigError::Validation { field, reason } => Self {
                kind: ConfigModalErrorKind::Semantic,
                field: Some((*field).to_owned()),
                message: format!("Invalid `{field}`: {reason}"),
            },
            ConfigError::InvalidPath { path, reason } => Self {
                kind: ConfigModalErrorKind::Schema,
                field: Some(path.clone()),
                message: format!("Invalid key `{path}`: {reason}"),
            },
            ConfigError::Io { path, message } => Self {
                kind: ConfigModalErrorKind::Io,
                field: None,
                message: format!("Failed to access `{path}`: {message}"),
            },
        }
    }
}

/// Result returned by [`ConfigTomlModal::save_and_reload`].
#[derive(Debug, Clone)]
pub struct ConfigSaveOutcome {
    /// Path that was atomically written and reloaded.
    pub path: PathBuf,
    /// Reloaded and verified [`KovaSettings`] now active.
    pub applied: KovaSettings,
    /// Canonical reloaded TOML contents.
    pub reloaded_toml: String,
}

/// Headless state for the `config.toml` modal dialog (`KOVA-114`).
///
/// Maintains a strict separation between the last-known-good applied [`SettingsDocument`] and
/// the user's editable draft buffer so invalid edits or I/O failures never corrupt applied
/// configuration and can always be rolled back cleanly.
#[derive(Debug, Clone)]
pub struct ConfigTomlModal {
    path: PathBuf,
    applied_doc: SettingsDocument,
    draft_toml: String,
    dirty: bool,
    inline_error: Option<ConfigModalError>,
}

impl ConfigTomlModal {
    /// Loads `config.toml` (or `settings.toml`) from `path`, falling back to Omakase defaults
    /// when the file does not exist yet.
    ///
    /// # Errors
    /// Returns [`ConfigError`] if an existing file cannot be read, parsed, or validated.
    pub fn load_from_file(path: impl Into<PathBuf>) -> Result<Self, ConfigError> {
        let path = path.into();
        let doc = SettingsDocument::load_or_default(&path)?;
        Ok(Self::from_document(path, doc))
    }

    /// Creates a modal seeded with an already-validated [`SettingsDocument`].
    #[must_use]
    pub fn from_document(path: impl Into<PathBuf>, document: SettingsDocument) -> Self {
        let draft_toml = document.to_toml_string();
        Self {
            path: path.into(),
            applied_doc: document,
            draft_toml,
            dirty: false,
            inline_error: None,
        }
    }

    /// Target file path (`config.toml` / `settings.toml`).
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Last-known-good applied [`KovaSettings`].
    #[must_use]
    pub fn applied_settings(&self) -> &KovaSettings {
        self.applied_doc.settings()
    }

    /// Last-known-good applied [`SettingsDocument`].
    #[must_use]
    pub const fn applied_document(&self) -> &SettingsDocument {
        &self.applied_doc
    }

    /// Current editable TOML buffer.
    #[must_use]
    pub fn draft_toml(&self) -> &str {
        &self.draft_toml
    }

    /// `true` when the draft differs from the last-known-good applied document.
    #[must_use]
    pub const fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Current inline validation or I/O error, if any.
    #[must_use]
    pub const fn inline_error(&self) -> Option<&ConfigModalError> {
        self.inline_error.as_ref()
    }

    /// Replaces the raw TOML draft buffer and runs live syntax + semantic + secret validation.
    ///
    /// Never mutates [`Self::applied_settings`]; errors are reported inline via
    /// [`Self::inline_error`].
    pub fn set_draft_toml(&mut self, toml: impl Into<String>) {
        self.draft_toml = toml.into();
        self.dirty = self.draft_toml != self.applied_doc.to_toml_string();
        match SettingsDocument::from_toml_str(&self.draft_toml) {
            Ok(_) => {
                self.inline_error = None;
            }
            Err(err) => {
                self.inline_error = Some(ConfigModalError::from_config_error(&err));
            }
        }
    }

    /// Applies a typed [`SettingUpdate`] to the draft buffer, validating syntax, semantic
    /// bounds, and secret policy without mutating [`Self::applied_settings`].
    ///
    /// # Errors
    /// Returns the inline [`ConfigModalError`] if the draft cannot be parsed or the update
    /// violates semantic constraints.
    pub fn edit_field(&mut self, update: SettingUpdate) -> Result<(), ConfigModalError> {
        let mut working = match SettingsDocument::from_toml_str(&self.draft_toml) {
            Ok(doc) => doc,
            Err(err) => {
                let modal_err = ConfigModalError::from_config_error(&err);
                self.inline_error = Some(modal_err.clone());
                return Err(modal_err);
            }
        };
        if let Err(err) = working.set_setting(update) {
            let modal_err = ConfigModalError::from_config_error(&err);
            self.inline_error = Some(modal_err.clone());
            return Err(modal_err);
        }
        self.draft_toml = working.to_toml_string();
        self.dirty = self.draft_toml != self.applied_doc.to_toml_string();
        self.inline_error = None;
        Ok(())
    }

    /// Validates the current draft (TOML syntax, schema, semantic bounds, and secret policy).
    ///
    /// # Errors
    /// Returns the inline [`ConfigModalError`] and stores it in [`Self::inline_error`].
    pub fn validate_draft(&mut self) -> Result<SettingsDocument, ConfigModalError> {
        match SettingsDocument::from_toml_str(&self.draft_toml) {
            Ok(doc) => {
                self.inline_error = None;
                Ok(doc)
            }
            Err(err) => {
                let modal_err = ConfigModalError::from_config_error(&err);
                self.inline_error = Some(modal_err.clone());
                Err(modal_err)
            }
        }
    }

    /// Discards unapplied draft edits and restores the draft buffer to the last-known-good
    /// applied document, clearing any inline error.
    pub fn rollback_draft(&mut self) {
        self.draft_toml = self.applied_doc.to_toml_string();
        self.dirty = false;
        self.inline_error = None;
    }

    /// Validates the draft, saves atomically to [`Self::path`], and reloads from disk to confirm
    /// the applied configuration.
    ///
    /// On validation error or atomic-write/reload failure, [`Self::applied_settings`] remains
    /// unchanged (last-known-good) and the error is recorded inline.
    ///
    /// # Errors
    /// Returns [`ConfigModalError`] on syntax, semantic, secret-policy, or filesystem I/O failure.
    pub fn save_and_reload(&mut self) -> Result<ConfigSaveOutcome, ConfigModalError> {
        let validated = self.validate_draft()?;
        if let Err(err) = validated.save_to_file(&self.path) {
            let modal_err = ConfigModalError::from_config_error(&err);
            self.inline_error = Some(modal_err.clone());
            return Err(modal_err);
        }
        let reloaded = match SettingsDocument::load_or_default(&self.path) {
            Ok(doc) => doc,
            Err(err) => {
                let modal_err = ConfigModalError::from_config_error(&err);
                self.inline_error = Some(modal_err.clone());
                return Err(modal_err);
            }
        };
        let reloaded_toml = reloaded.to_toml_string();
        let applied = reloaded.settings().clone();
        self.applied_doc = reloaded;
        self.draft_toml.clone_from(&reloaded_toml);
        self.dirty = false;
        self.inline_error = None;
        Ok(ConfigSaveOutcome {
            path: self.path.clone(),
            applied,
            reloaded_toml,
        })
    }
}

/// Renders [`ConfigTomlModal`] as a centered GPUI overlay reusing the Settings palette.
#[must_use]
pub fn render_config_toml_modal(modal: &ConfigTomlModal, theme: &KovaTheme) -> Stateful<Div> {
    let cp = ControlPalette::from_theme(theme);
    let elevated = hsla_from_rgba(theme.surfaces().elevated);
    let border_strong = hsla_from_rgba(theme.borders().island);
    let border_subtle = hsla_from_rgba(theme.borders().subtle);
    let mut backdrop = hsla_from_rgba(theme.surfaces().overlay);
    backdrop.a = backdrop.a.min(0.55);

    let mut card = div()
        .id("config-toml-modal-card")
        .w(px(620.0))
        .max_w_full()
        .flex()
        .flex_col()
        .gap(px(10.0))
        .p(px(16.0))
        .rounded(px(10.0))
        .border_1()
        .border_color(border_strong)
        .bg(elevated)
        .shadow_lg()
        .occlude()
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(
                    div()
                        .text_size(px(14.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(cp.text)
                        .child("Edit config.toml"),
                )
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(cp.text_muted)
                        .child(modal.path().display().to_string()),
                ),
        )
        .child(
            div()
                .p(px(10.0))
                .rounded(px(6.0))
                .border_1()
                .border_color(border_subtle)
                .bg(cp.input)
                .text_size(px(11.5))
                .text_color(cp.text)
                .child(modal.draft_toml().to_owned()),
        );

    if let Some(err) = modal.inline_error() {
        card = card.child(
            div()
                .px(px(8.0))
                .py(px(6.0))
                .rounded(px(5.0))
                .border_1()
                .border_color(cp.danger.border)
                .bg(cp.danger.subtle_bg)
                .text_size(px(11.5))
                .text_color(cp.danger.subtle_fg)
                .child(err.message.clone()),
        );
    }

    div()
        .id("config-toml-modal-overlay")
        .absolute()
        .inset_0()
        .occlude()
        .flex()
        .items_center()
        .justify_center()
        .bg(backdrop)
        .child(card)
}
