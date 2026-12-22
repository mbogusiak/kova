//! Headless state controller and GPUI modal dialog for `+ Add Data Source` / `Properties…` (`KOVA-067`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use gpui::{
    ClickEvent, ClipboardItem, Context, Div, FontWeight, InteractiveElement as _, Keystroke,
    MouseButton, ParentElement as _, PathPromptOptions, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _, Window, div, px,
};
use kova_theme::PluginVariant;

use crate::controls::{
    Button, ControlPalette, NumericInput, SelectInput, TextInput, TextInputEvent, TextInputState,
    ToggleSwitch,
};
use crate::database::explorer::render_header_database_icon;
use crate::database::{
    ConnectionScope, ConnectionTestError, ConnectionTestSuccess, DataSourceConfig, DataSourceId,
    DataSourceSecrets, DatabaseCommand, DbEngine, EnvironmentTag, PasswordStorage, SecretRef,
    SshAuthMethod, SshTunnelConfig, SslConfig, SslMode,
};
use crate::document::StatusKind;
use crate::shell::WorkspaceShell;
use crate::theme::{KovaTheme, hsla_from_rgba};

const MODAL_WIDTH_PX: f32 = 580.0;
const MODAL_MAX_HEIGHT_PX: f32 = 660.0;

/// Creation vs editing mode of [`AddDataSourceModal`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModalMode {
    /// Creating a brand new data source.
    Create,
    /// Editing an existing data source identified by `DataSourceId`.
    Edit(DataSourceId),
}

/// Active tab inside [`AddDataSourceModal`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum AddSourceTab {
    /// Driver connection settings (`Name`, `Host`, `Port`, `Database`, `User`, `Password`, `File`).
    #[default]
    General,
    /// TLS / SSL verification and `OpenSSH` tunnel configuration.
    SshSsl,
}

/// Focusable form field identifiers inside [`AddDataSourceModal`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AddSourceField {
    /// Optional display name.
    Name,
    /// Environment safety tag (`None`, `Dev`, `Staging`, `Prod`).
    Environment,
    /// Read-only protection toggle.
    ReadOnly,
    /// Network host.
    Host,
    /// Network TCP port.
    Port,
    /// Target database / catalog name.
    Database,
    /// `SQLite` database file path or `:memory:`.
    FilePath,
    /// Database username.
    Username,
    /// Database password.
    Password,
    /// Credential storage policy (`Keychain`, `SessionOnly`, `Prompt`).
    PasswordStorage,
    /// TLS/SSL mode selector.
    SslMode,
    /// CA PEM path.
    CaCert,
    /// Client PEM certificate path.
    ClientCert,
    /// Client PEM private key path.
    ClientKey,
    /// `Use SSH tunnel` toggle.
    SshEnabled,
    /// SSH bastion host.
    SshHost,
    /// SSH bastion port.
    SshPort,
    /// SSH login username.
    SshUser,
    /// SSH auth method (`KeyPair`, `Agent`, `Password`).
    SshAuthMethod,
    /// SSH private key path.
    SshKeyPath,
    /// SSH key passphrase.
    SshPassphrase,
    /// SSH password.
    SshPassword,
}

/// Drop-down menu currently expanded inside [`AddDataSourceModal`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OpenSelectDropdown {
    /// Environment selector.
    Environment,
    /// Password storage selector.
    PasswordStorage,
    /// SSL mode selector.
    SslMode,
    /// SSH auth method selector.
    SshAuthMethod,
}

/// Target path field for native OS `Browse…` file selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BrowsePathField {
    /// SQLite database file.
    SqliteFile,
    /// SSL CA certificate.
    CaCert,
    /// SSL client certificate.
    ClientCert,
    /// SSL client private key.
    ClientKey,
    /// SSH private key.
    SshKeyPath,
}

/// Live state of the `Test Connection` check inside [`AddDataSourceModal`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum TestConnectionState {
    /// No test run yet or form edited after last test.
    #[default]
    Idle,
    /// Asynchronous connection test in flight.
    Testing {
        /// Request identifier for cancellation and stale-reply filtering.
        request_id: u64,
    },
    /// Test connection succeeded.
    Succeeded {
        /// Server version string returned by the database.
        server_version: Option<String>,
        /// Round-trip latency in milliseconds.
        latency_ms: u64,
    },
    /// Test connection failed.
    Failed {
        /// Concise failure summary.
        summary: String,
        /// Optional diagnostic detail.
        detail: Option<String>,
    },
}

/// Outcome of feeding a keystroke to [`AddDataSourceModal::handle_key`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AddSourceKeyOutcome {
    /// Modal consumed the key internally (editing, tabbing, toggling).
    Consumed,
    /// User submitted the form (`Enter`).
    Submit,
    /// User pressed `Escape` to close the modal (optionally cancelling an active test).
    Close {
        /// Active `TestConnection` request ID to cancel, if one was running.
        cancel_test_id: Option<u64>,
    },
    /// `Cmd+C` / `Cmd+X` (`Ctrl` on Linux/Windows): put `text` on the system clipboard.
    CopyToClipboard {
        /// Text of the focused field.
        text: String,
    },
    /// `Cmd+V` / `Ctrl+V`: the host reads the system clipboard and calls
    /// [`AddDataSourceModal::paste_text`].
    PasteFromClipboard,
}

/// Headless state & validation controller for `+ Add Data Source` (`KOVA-067`).
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "modal state tracks independent visibility/port-touched/read-only UI toggles"
)]
pub struct AddDataSourceModal {
    mode: ModalMode,
    existing_id: Option<DataSourceId>,
    active_tab: AddSourceTab,
    engine: DbEngine,
    port_touched: bool,
    focused_field: AddSourceField,
    open_dropdown: Option<OpenSelectDropdown>,

    name: TextInputState,
    scope: ConnectionScope,
    active_project_id: Option<String>,
    environment: EnvironmentTag,
    read_only: bool,
    host: TextInputState,
    port: TextInputState,
    database: TextInputState,
    file_path: TextInputState,
    username: TextInputState,
    password: TextInputState,
    show_password: bool,
    password_storage: PasswordStorage,

    ssl_mode: SslMode,
    ca_cert: TextInputState,
    client_cert: TextInputState,
    client_key: TextInputState,

    ssh_enabled: bool,
    ssh_host: TextInputState,
    ssh_port: TextInputState,
    ssh_user: TextInputState,
    ssh_auth_method: SshAuthMethod,
    ssh_key_path: TextInputState,
    ssh_passphrase: TextInputState,
    ssh_password: TextInputState,
    show_ssh_secret: bool,

    validation_errors: BTreeMap<AddSourceField, String>,
    show_validation: bool,
    test_state: TestConnectionState,
}

impl Default for AddDataSourceModal {
    fn default() -> Self {
        Self::new_create()
    }
}

impl AddDataSourceModal {
    /// Opens a fresh modal in `Create` mode defaulting to `PostgreSQL`.
    #[must_use]
    pub fn new_create() -> Self {
        Self {
            mode: ModalMode::Create,
            existing_id: None,
            active_tab: AddSourceTab::General,
            engine: DbEngine::PostgreSql,
            port_touched: false,
            focused_field: AddSourceField::Host,
            open_dropdown: None,
            name: TextInputState::default(),
            scope: ConnectionScope::Global,
            active_project_id: None,
            environment: EnvironmentTag::None,
            read_only: false,
            host: TextInputState::new("localhost"),
            port: TextInputState::new("5432"),
            database: TextInputState::default(),
            file_path: TextInputState::default(),
            username: TextInputState::default(),
            password: TextInputState::default(),
            show_password: false,
            password_storage: PasswordStorage::Keychain,
            ssl_mode: SslMode::Prefer,
            ca_cert: TextInputState::default(),
            client_cert: TextInputState::default(),
            client_key: TextInputState::default(),
            ssh_enabled: false,
            ssh_host: TextInputState::default(),
            ssh_port: TextInputState::new("22"),
            ssh_user: TextInputState::default(),
            ssh_auth_method: SshAuthMethod::KeyPair,
            ssh_key_path: TextInputState::new("~/.ssh/id_ed25519"),
            ssh_passphrase: TextInputState::default(),
            ssh_password: TextInputState::default(),
            show_ssh_secret: false,
            validation_errors: BTreeMap::new(),
            show_validation: false,
            test_state: TestConnectionState::Idle,
        }
    }

    /// Opens the modal pre-populated with an existing [`DataSourceConfig`] in `Edit` mode.
    #[must_use]
    pub fn from_existing(config: &DataSourceConfig) -> Self {
        let port_str = config
            .port
            .or_else(|| config.engine.default_port())
            .map_or_else(String::new, |p| p.to_string());
        let port_touched = config.port.is_some() && config.port != config.engine.default_port();
        Self {
            mode: ModalMode::Edit(config.id.clone()),
            existing_id: Some(config.id.clone()),
            active_tab: AddSourceTab::General,
            engine: config.engine,
            port_touched,
            focused_field: if config.engine.is_file_based() {
                AddSourceField::FilePath
            } else {
                AddSourceField::Host
            },
            open_dropdown: None,
            name: TextInputState::new(&config.name),
            scope: config.scope.clone(),
            active_project_id: config.scope.project_id().map(str::to_owned),
            environment: config.environment,
            read_only: config.read_only,
            host: TextInputState::new(config.host.as_deref().unwrap_or("localhost")),
            port: TextInputState::new(port_str),
            database: TextInputState::new(config.database.as_deref().unwrap_or("")),
            file_path: TextInputState::new(
                config
                    .file_path
                    .as_deref()
                    .map_or_else(String::new, |p| p.display().to_string()),
            ),
            username: TextInputState::new(config.username.as_deref().unwrap_or("")),
            password: TextInputState::default(),
            show_password: false,
            password_storage: config.password_storage,
            ssl_mode: config.ssl.mode,
            ca_cert: TextInputState::new(
                config
                    .ssl
                    .ca_cert
                    .as_deref()
                    .map_or_else(String::new, |p| p.display().to_string()),
            ),
            client_cert: TextInputState::new(
                config
                    .ssl
                    .client_cert
                    .as_deref()
                    .map_or_else(String::new, |p| p.display().to_string()),
            ),
            client_key: TextInputState::new(
                config
                    .ssl
                    .client_key
                    .as_deref()
                    .map_or_else(String::new, |p| p.display().to_string()),
            ),
            ssh_enabled: config.ssh.enabled,
            ssh_host: TextInputState::new(&config.ssh.host),
            ssh_port: TextInputState::new(config.ssh.port.to_string()),
            ssh_user: TextInputState::new(&config.ssh.username),
            ssh_auth_method: config.ssh.auth_method,
            ssh_key_path: TextInputState::new(config.ssh.private_key_path.as_deref().map_or_else(
                || "~/.ssh/id_ed25519".to_owned(),
                |p| p.display().to_string(),
            )),
            ssh_passphrase: TextInputState::default(),
            ssh_password: TextInputState::default(),
            show_ssh_secret: false,
            validation_errors: BTreeMap::new(),
            show_validation: false,
            test_state: TestConnectionState::Idle,
        }
    }

    /// Sets the active project ID offered by the `Scope` selector (`KOVA-107`).
    pub fn set_active_project_id(&mut self, project_id: Option<String>) {
        self.active_project_id = project_id;
    }

    /// Returns the currently selected profile scope (`Global` or `Project`).
    #[must_use]
    pub const fn scope(&self) -> &ConnectionScope {
        &self.scope
    }

    /// Updates the profile scope without modifying `DataSourceId` or `SecretRef`.
    pub fn set_scope(&mut self, scope: ConnectionScope) {
        self.scope = scope;
    }

    /// Returns modal mode (`Create` or `Edit`).
    #[must_use]
    pub const fn mode(&self) -> &ModalMode {
        &self.mode
    }

    /// Returns the active tab (`General` or `SshSsl`).
    #[must_use]
    pub const fn active_tab(&self) -> AddSourceTab {
        self.active_tab
    }

    /// Switches tab (SQLite forces `General`).
    pub fn set_tab(&mut self, tab: AddSourceTab) {
        self.open_dropdown = None;
        self.active_tab = if self.engine.is_file_based() {
            AddSourceTab::General
        } else {
            tab
        };
        self.ensure_valid_focus();
    }

    /// Currently selected database engine.
    #[must_use]
    pub const fn engine(&self) -> DbEngine {
        self.engine
    }

    /// Switches engine, auto-updating default port (`5432` ↔ `3306`) unless `port_touched`.
    pub fn select_engine(&mut self, engine: DbEngine) {
        if self.engine == engine {
            return;
        }
        self.engine = engine;
        self.open_dropdown = None;
        if engine.is_file_based() {
            self.active_tab = AddSourceTab::General;
            self.ssh_enabled = false;
        } else if !self.port_touched
            && let Some(default_port) = engine.default_port()
        {
            self.port = TextInputState::new(default_port.to_string());
        }
        self.test_state = TestConnectionState::Idle;
        self.validation_errors.clear();
        self.ensure_valid_focus();
    }

    /// Returns the currently focused field.
    #[must_use]
    pub const fn focused_field(&self) -> AddSourceField {
        self.focused_field
    }

    /// Moves focus to `field`.
    pub fn focus_field(&mut self, field: AddSourceField) {
        self.focused_field = field;
        self.open_dropdown = None;
    }

    /// Returns the currently expanded drop-down menu, if any.
    #[must_use]
    pub const fn open_dropdown(&self) -> Option<OpenSelectDropdown> {
        self.open_dropdown
    }

    /// Toggles `dropdown` open or closed and focuses its corresponding field.
    pub fn toggle_dropdown(&mut self, dropdown: OpenSelectDropdown) {
        self.focused_field = Self::field_for_dropdown(dropdown);
        self.open_dropdown = if self.open_dropdown == Some(dropdown) {
            None
        } else {
            Some(dropdown)
        };
    }

    /// Closes any currently open drop-down menu, returning `true` if one was open.
    pub fn close_dropdown(&mut self) -> bool {
        self.open_dropdown.take().is_some()
    }

    /// Returns the current port text.
    #[must_use]
    pub fn port_text(&self) -> &str {
        self.port.text()
    }

    /// Returns whether the user manually customized the port.
    #[must_use]
    pub const fn is_port_touched(&self) -> bool {
        self.port_touched
    }

    /// Returns current validation errors (populated after `validate` / `Save` / `Test`).
    #[must_use]
    pub const fn validation_errors(&self) -> &BTreeMap<AddSourceField, String> {
        &self.validation_errors
    }

    /// Returns the current `Test Connection` state.
    #[must_use]
    pub const fn test_state(&self) -> &TestConnectionState {
        &self.test_state
    }

    /// Updates a text field programmatically (useful in tests and `Browse…` callbacks).
    pub fn set_field_text(&mut self, field: AddSourceField, value: &str) {
        if field == AddSourceField::Port {
            self.port_touched = true;
        }
        if let Some(state) = self.text_state_mut(field) {
            *state = TextInputState::new(value);
        }
        self.validation_errors.remove(&field);
        self.test_state = TestConnectionState::Idle;
    }

    /// Applies a path selected from the native OS file picker.
    pub fn apply_browsed_path(&mut self, target: BrowsePathField, path: &Path) {
        let field = match target {
            BrowsePathField::SqliteFile => AddSourceField::FilePath,
            BrowsePathField::CaCert => AddSourceField::CaCert,
            BrowsePathField::ClientCert => AddSourceField::ClientCert,
            BrowsePathField::ClientKey => AddSourceField::ClientKey,
            BrowsePathField::SshKeyPath => AddSourceField::SshKeyPath,
        };
        let display = path.display().to_string();
        self.set_field_text(field, &display);
        self.focused_field = field;
    }

    /// Ordered visible fields on the active tab for `Tab` / `Shift+Tab` cycling.
    #[must_use]
    pub fn visible_fields(&self) -> Vec<AddSourceField> {
        match self.active_tab {
            AddSourceTab::General => {
                if self.engine.is_file_based() {
                    vec![
                        AddSourceField::Name,
                        AddSourceField::Environment,
                        AddSourceField::ReadOnly,
                        AddSourceField::FilePath,
                    ]
                } else {
                    vec![
                        AddSourceField::Name,
                        AddSourceField::Environment,
                        AddSourceField::ReadOnly,
                        AddSourceField::Host,
                        AddSourceField::Port,
                        AddSourceField::Database,
                        AddSourceField::Username,
                        AddSourceField::Password,
                        AddSourceField::PasswordStorage,
                    ]
                }
            }
            AddSourceTab::SshSsl => {
                let mut fields = vec![AddSourceField::SslMode];
                if self.ssl_mode != SslMode::Disable {
                    fields.push(AddSourceField::CaCert);
                    fields.push(AddSourceField::ClientCert);
                    fields.push(AddSourceField::ClientKey);
                }
                fields.push(AddSourceField::SshEnabled);
                if self.ssh_enabled {
                    fields.push(AddSourceField::SshHost);
                    fields.push(AddSourceField::SshPort);
                    fields.push(AddSourceField::SshUser);
                    fields.push(AddSourceField::SshAuthMethod);
                    match self.ssh_auth_method {
                        SshAuthMethod::KeyPair => {
                            fields.push(AddSourceField::SshKeyPath);
                            fields.push(AddSourceField::SshPassphrase);
                        }
                        SshAuthMethod::Password => {
                            fields.push(AddSourceField::SshPassword);
                        }
                        SshAuthMethod::Agent => {}
                    }
                }
                fields
            }
        }
    }

    /// Validates all form inputs, returning a deterministic map of invalid fields to messages.
    #[must_use]
    pub fn validate(&self) -> BTreeMap<AddSourceField, String> {
        let mut errors = BTreeMap::new();
        if self.engine.is_file_based() {
            if self.file_path.text().trim().is_empty() {
                errors.insert(
                    AddSourceField::FilePath,
                    "Enter a SQLite file path or ':memory:'".to_owned(),
                );
            }
            return errors;
        }

        if self.host.text().trim().is_empty() {
            errors.insert(AddSourceField::Host, "Host cannot be empty".to_owned());
        }
        if parse_port(self.port.text()).is_none() {
            errors.insert(
                AddSourceField::Port,
                "Port must be a number in 1..=65535".to_owned(),
            );
        }

        if self.ssl_mode != SslMode::Disable {
            let has_cert = !self.client_cert.text().trim().is_empty();
            let has_key = !self.client_key.text().trim().is_empty();
            if has_cert && !has_key {
                errors.insert(
                    AddSourceField::ClientKey,
                    "Client key is required when client cert is set".to_owned(),
                );
            } else if has_key && !has_cert {
                errors.insert(
                    AddSourceField::ClientCert,
                    "Client cert is required when client key is set".to_owned(),
                );
            }
        }

        if self.ssh_enabled {
            if self.ssh_host.text().trim().is_empty() {
                errors.insert(
                    AddSourceField::SshHost,
                    "SSH host cannot be empty".to_owned(),
                );
            }
            if parse_port(self.ssh_port.text()).is_none() {
                errors.insert(
                    AddSourceField::SshPort,
                    "SSH port must be a number in 1..=65535".to_owned(),
                );
            }
            if self.ssh_user.text().trim().is_empty() {
                errors.insert(
                    AddSourceField::SshUser,
                    "SSH username cannot be empty".to_owned(),
                );
            }
            if self.ssh_auth_method == SshAuthMethod::KeyPair
                && self.ssh_key_path.text().trim().is_empty()
            {
                errors.insert(
                    AddSourceField::SshKeyPath,
                    "Private key path is required for Key Pair auth".to_owned(),
                );
            }
        }

        errors
    }

    /// Builds a password-free preview URL from the current form values.
    #[must_use]
    pub fn build_preview_url(&self) -> String {
        self.build_draft_config(DataSourceId("preview".to_owned()))
            .preview_url()
    }

    /// Validates the form and builds `(DataSourceConfig, DataSourceSecrets)` for persistence.
    ///
    /// # Errors
    ///
    /// Returns the map of field-level validation errors if any input is invalid.
    pub fn build_config_and_secrets(
        &mut self,
        generated_id: impl FnOnce() -> DataSourceId,
    ) -> Result<(DataSourceConfig, DataSourceSecrets), BTreeMap<AddSourceField, String>> {
        let errors = self.validate();
        self.show_validation = true;
        self.validation_errors.clone_from(&errors);
        if !errors.is_empty() {
            if let Some(&first_err_field) = errors.keys().next() {
                self.switch_tab_for_field(first_err_field);
                self.focused_field = first_err_field;
            }
            return Err(errors);
        }

        let id = self.existing_id.clone().unwrap_or_else(generated_id);
        let config = self.build_draft_config(id);
        let secrets = DataSourceSecrets {
            password: non_empty_owned(self.password.text()),
            ssh_password: if self.ssh_enabled && self.ssh_auth_method == SshAuthMethod::Password {
                non_empty_owned(self.ssh_password.text())
            } else {
                None
            },
            ssh_passphrase: if self.ssh_enabled && self.ssh_auth_method == SshAuthMethod::KeyPair {
                non_empty_owned(self.ssh_passphrase.text())
            } else {
                None
            },
        };
        Ok((config, secrets))
    }

    /// Starts a `Test Connection` request if validation passes.
    ///
    /// # Errors
    ///
    /// Returns field validation errors when the form is incomplete or invalid.
    pub fn begin_test(
        &mut self,
        request_id: u64,
    ) -> Result<DatabaseCommand, BTreeMap<AddSourceField, String>> {
        let (config, secrets) =
            self.build_config_and_secrets(|| DataSourceId(format!("test-{request_id}")))?;
        self.test_state = TestConnectionState::Testing { request_id };
        Ok(DatabaseCommand::TestConnection {
            request_id,
            config,
            secrets,
        })
    }

    /// Cancels an active `Test Connection` request if one is running.
    pub fn cancel_test(&mut self) -> Option<DatabaseCommand> {
        if let TestConnectionState::Testing { request_id } = self.test_state {
            self.test_state = TestConnectionState::Idle;
            Some(DatabaseCommand::CancelTestConnection { request_id })
        } else {
            None
        }
    }

    /// Applies an async `TestConnectionResult`, ignoring stale `request_id` responses.
    pub fn apply_test_result(
        &mut self,
        request_id: u64,
        outcome: Result<ConnectionTestSuccess, ConnectionTestError>,
    ) {
        let TestConnectionState::Testing {
            request_id: active_id,
        } = self.test_state
        else {
            return;
        };
        if active_id != request_id {
            return;
        }
        self.test_state = match outcome {
            Ok(ok) => TestConnectionState::Succeeded {
                server_version: ok.server_version,
                latency_ms: ok.latency_ms,
            },
            Err(err) => TestConnectionState::Failed {
                summary: err.summary,
                detail: err.detail,
            },
        };
    }

    /// Handles a GPUI keystroke while the modal owns input focus.
    pub fn handle_key(&mut self, keystroke: &Keystroke) -> AddSourceKeyOutcome {
        let mods = &keystroke.modifiers;
        let key = keystroke.key.as_str();

        if key == "escape" && !mods.platform && !mods.control && !mods.alt {
            if self.open_dropdown.take().is_some() {
                return AddSourceKeyOutcome::Consumed;
            }
            let cancel_test_id = match self.test_state {
                TestConnectionState::Testing { request_id } => Some(request_id),
                _ => None,
            };
            return AddSourceKeyOutcome::Close { cancel_test_id };
        }

        if key == "tab" && !mods.platform && !mods.control && !mods.alt {
            self.open_dropdown = None;
            self.cycle_focus(!mods.shift);
            return AddSourceKeyOutcome::Consumed;
        }

        if key == "enter" && (mods.platform || mods.control) && !mods.alt {
            return AddSourceKeyOutcome::Submit;
        }

        if key == "enter" && !mods.platform && !mods.control && !mods.alt {
            if self.open_dropdown.take().is_some() {
                return AddSourceKeyOutcome::Consumed;
            }
            if matches!(
                self.focused_field,
                AddSourceField::ReadOnly | AddSourceField::SshEnabled
            ) {
                self.toggle_focused_bool();
                return AddSourceKeyOutcome::Consumed;
            }
            if let Some(dropdown) = Self::dropdown_for_field(self.focused_field) {
                self.open_dropdown = Some(dropdown);
                return AddSourceKeyOutcome::Consumed;
            }
            return AddSourceKeyOutcome::Submit;
        }

        if mods.platform || mods.control {
            if !mods.alt
                && let Some(outcome) = self.handle_clipboard_key(key, mods.shift)
            {
                return outcome;
            }
            return AddSourceKeyOutcome::Consumed;
        }

        if matches!(
            self.focused_field,
            AddSourceField::ReadOnly | AddSourceField::SshEnabled
        ) && !mods.alt
            && (key == "space" || key == "left" || key == "right")
        {
            self.toggle_focused_bool();
            return AddSourceKeyOutcome::Consumed;
        }

        if Self::dropdown_for_field(self.focused_field).is_some() && !mods.alt {
            match key {
                "space" | "down" => {
                    self.cycle_focused_select(1);
                    return AddSourceKeyOutcome::Consumed;
                }
                "up" => {
                    self.cycle_focused_select(-1);
                    return AddSourceKeyOutcome::Consumed;
                }
                _ => {}
            }
        }

        self.handle_text_edit_key(keystroke)
    }

    /// Pastes clipboard `text` into the focused text field (replacing a select-all).
    pub fn paste_text(&mut self, text: &str) {
        let field = self.focused_field;
        if let Some(state) = self.text_state_mut(field)
            && state.paste(text) == TextInputEvent::Edited
        {
            self.on_field_mutated(field);
        }
    }

    /// Whether `field` holds a secret that must never reach the clipboard.
    const fn is_secret_field(field: AddSourceField) -> bool {
        matches!(
            field,
            AddSourceField::Password | AddSourceField::SshPassphrase | AddSourceField::SshPassword
        )
    }

    /// `Cmd`/`Ctrl` + `A`/`C`/`X`/`V`/`Backspace` on the focused text field; `None` for other keys
    /// or when the focused control is not a text field.
    fn handle_clipboard_key(&mut self, key: &str, shift: bool) -> Option<AddSourceKeyOutcome> {
        let field = self.focused_field;
        let secret = Self::is_secret_field(field);
        let state = self.text_state_mut(field)?;
        match (key, shift) {
            ("backspace", _) => {
                state.clear();
                self.on_field_mutated(field);
                Some(AddSourceKeyOutcome::Consumed)
            }
            ("a", false) => {
                state.select_all();
                Some(AddSourceKeyOutcome::Consumed)
            }
            ("c", false) if !secret && !state.text().is_empty() => {
                Some(AddSourceKeyOutcome::CopyToClipboard {
                    text: state.copy_text().to_owned(),
                })
            }
            ("x", false) if !secret => {
                let text = state.cut()?;
                self.on_field_mutated(field);
                Some(AddSourceKeyOutcome::CopyToClipboard { text })
            }
            ("v", false) => Some(AddSourceKeyOutcome::PasteFromClipboard),
            _ => None,
        }
    }

    fn handle_text_edit_key(&mut self, keystroke: &Keystroke) -> AddSourceKeyOutcome {
        let mods = &keystroke.modifiers;
        let key = keystroke.key.as_str();
        if !mods.alt
            && matches!(
                key,
                "backspace" | "delete" | "left" | "right" | "home" | "end"
            )
        {
            let field = self.focused_field;
            if let Some(state) = self.text_state_mut(field)
                && state.handle_named_key(key) == TextInputEvent::Edited
            {
                self.on_field_mutated(field);
            }
            return AddSourceKeyOutcome::Consumed;
        }

        let is_character_key = key.chars().count() == 1 || key == "space";
        if (!mods.alt || is_character_key)
            && let Some(text) = keystroke.key_char.as_deref()
            && !text.is_empty()
            && !text
                .chars()
                .any(|ch| ch.is_control() || ('\u{f700}'..='\u{f8ff}').contains(&ch))
        {
            let field = self.focused_field;
            if let Some(state) = self.text_state_mut(field)
                && state.insert(text) == TextInputEvent::Edited
            {
                self.on_field_mutated(field);
            }
            return AddSourceKeyOutcome::Consumed;
        }
        if !mods.alt && key == "space" {
            let field = self.focused_field;
            if let Some(state) = self.text_state_mut(field)
                && state.insert(" ") == TextInputEvent::Edited
            {
                self.on_field_mutated(field);
            }
        }

        AddSourceKeyOutcome::Consumed
    }

    fn on_field_mutated(&mut self, field: AddSourceField) {
        if field == AddSourceField::Port {
            self.port_touched = true;
        }
        self.validation_errors.remove(&field);
        self.test_state = TestConnectionState::Idle;
    }

    fn cycle_focus(&mut self, forward: bool) {
        let fields = self.visible_fields();
        if fields.is_empty() {
            return;
        }
        let pos = fields
            .iter()
            .position(|&f| f == self.focused_field)
            .unwrap_or(0);
        let next = if forward {
            (pos + 1) % fields.len()
        } else {
            (pos + fields.len() - 1) % fields.len()
        };
        self.focused_field = fields[next];
    }

    fn ensure_valid_focus(&mut self) {
        let fields = self.visible_fields();
        if let Some(dropdown) = self.open_dropdown
            && !fields.contains(&Self::field_for_dropdown(dropdown))
        {
            self.open_dropdown = None;
        }
        if !fields.contains(&self.focused_field)
            && let Some(&first) = fields.first()
        {
            self.focused_field = first;
        }
    }

    const fn switch_tab_for_field(&mut self, field: AddSourceField) {
        match field {
            AddSourceField::Name
            | AddSourceField::Environment
            | AddSourceField::ReadOnly
            | AddSourceField::Host
            | AddSourceField::Port
            | AddSourceField::Database
            | AddSourceField::FilePath
            | AddSourceField::Username
            | AddSourceField::Password
            | AddSourceField::PasswordStorage => self.active_tab = AddSourceTab::General,
            AddSourceField::SslMode
            | AddSourceField::CaCert
            | AddSourceField::ClientCert
            | AddSourceField::ClientKey
            | AddSourceField::SshEnabled
            | AddSourceField::SshHost
            | AddSourceField::SshPort
            | AddSourceField::SshUser
            | AddSourceField::SshAuthMethod
            | AddSourceField::SshKeyPath
            | AddSourceField::SshPassphrase
            | AddSourceField::SshPassword => self.active_tab = AddSourceTab::SshSsl,
        }
    }

    fn toggle_focused_bool(&mut self) {
        match self.focused_field {
            AddSourceField::ReadOnly => self.read_only = !self.read_only,
            AddSourceField::SshEnabled => {
                self.ssh_enabled = !self.ssh_enabled;
                self.ensure_valid_focus();
            }
            _ => {}
        }
    }

    const fn dropdown_for_field(field: AddSourceField) -> Option<OpenSelectDropdown> {
        match field {
            AddSourceField::Environment => Some(OpenSelectDropdown::Environment),
            AddSourceField::PasswordStorage => Some(OpenSelectDropdown::PasswordStorage),
            AddSourceField::SslMode => Some(OpenSelectDropdown::SslMode),
            AddSourceField::SshAuthMethod => Some(OpenSelectDropdown::SshAuthMethod),
            _ => None,
        }
    }

    const fn field_for_dropdown(dropdown: OpenSelectDropdown) -> AddSourceField {
        match dropdown {
            OpenSelectDropdown::Environment => AddSourceField::Environment,
            OpenSelectDropdown::PasswordStorage => AddSourceField::PasswordStorage,
            OpenSelectDropdown::SslMode => AddSourceField::SslMode,
            OpenSelectDropdown::SshAuthMethod => AddSourceField::SshAuthMethod,
        }
    }

    fn cycle_focused_select(&mut self, delta: isize) {
        match self.focused_field {
            AddSourceField::Environment => {
                self.environment = cycle_slice(&EnvironmentTag::ALL, self.environment, delta);
            }
            AddSourceField::PasswordStorage => {
                self.password_storage =
                    cycle_slice(&PasswordStorage::ALL, self.password_storage, delta);
            }
            AddSourceField::SslMode => {
                self.ssl_mode = cycle_slice(&SslMode::ALL, self.ssl_mode, delta);
                self.ensure_valid_focus();
            }
            AddSourceField::SshAuthMethod => {
                self.ssh_auth_method =
                    cycle_slice(&SshAuthMethod::ALL, self.ssh_auth_method, delta);
                self.ensure_valid_focus();
            }
            _ => {}
        }
    }

    fn text_state_mut(&mut self, field: AddSourceField) -> Option<&mut TextInputState> {
        Some(match field {
            AddSourceField::Name => &mut self.name,
            AddSourceField::Host => &mut self.host,
            AddSourceField::Port => &mut self.port,
            AddSourceField::Database => &mut self.database,
            AddSourceField::FilePath => &mut self.file_path,
            AddSourceField::Username => &mut self.username,
            AddSourceField::Password => &mut self.password,
            AddSourceField::CaCert => &mut self.ca_cert,
            AddSourceField::ClientCert => &mut self.client_cert,
            AddSourceField::ClientKey => &mut self.client_key,
            AddSourceField::SshHost => &mut self.ssh_host,
            AddSourceField::SshPort => &mut self.ssh_port,
            AddSourceField::SshUser => &mut self.ssh_user,
            AddSourceField::SshKeyPath => &mut self.ssh_key_path,
            AddSourceField::SshPassphrase => &mut self.ssh_passphrase,
            AddSourceField::SshPassword => &mut self.ssh_password,
            AddSourceField::Environment
            | AddSourceField::ReadOnly
            | AddSourceField::PasswordStorage
            | AddSourceField::SslMode
            | AddSourceField::SshEnabled
            | AddSourceField::SshAuthMethod => return None,
        })
    }

    fn text_state(&self, field: AddSourceField) -> Option<&TextInputState> {
        Some(match field {
            AddSourceField::Name => &self.name,
            AddSourceField::Host => &self.host,
            AddSourceField::Port => &self.port,
            AddSourceField::Database => &self.database,
            AddSourceField::FilePath => &self.file_path,
            AddSourceField::Username => &self.username,
            AddSourceField::Password => &self.password,
            AddSourceField::CaCert => &self.ca_cert,
            AddSourceField::ClientCert => &self.client_cert,
            AddSourceField::ClientKey => &self.client_key,
            AddSourceField::SshHost => &self.ssh_host,
            AddSourceField::SshPort => &self.ssh_port,
            AddSourceField::SshUser => &self.ssh_user,
            AddSourceField::SshKeyPath => &self.ssh_key_path,
            AddSourceField::SshPassphrase => &self.ssh_passphrase,
            AddSourceField::SshPassword => &self.ssh_password,
            AddSourceField::Environment
            | AddSourceField::ReadOnly
            | AddSourceField::PasswordStorage
            | AddSourceField::SslMode
            | AddSourceField::SshEnabled
            | AddSourceField::SshAuthMethod => return None,
        })
    }

    fn build_draft_config(&self, id: DataSourceId) -> DataSourceConfig {
        let secret_ref = match self.password_storage {
            PasswordStorage::Keychain => SecretRef::Keychain(id.clone()),
            PasswordStorage::SessionOnly => SecretRef::SessionOnly,
            PasswordStorage::Prompt => SecretRef::Prompt,
        };
        if self.engine.is_file_based() {
            return DataSourceConfig {
                id,
                name: self.name.text().trim().to_owned(),
                engine: self.engine,
                scope: self.scope.clone(),
                host: None,
                port: None,
                database: None,
                file_path: non_empty_owned(self.file_path.text()).map(PathBuf::from),
                username: None,
                environment: self.environment,
                read_only: self.read_only,
                ssl: SslConfig::default(),
                ssh: SshTunnelConfig::default(),
                password_storage: PasswordStorage::Prompt,
                secret_ref: SecretRef::Prompt,
            };
        }

        DataSourceConfig {
            id,
            name: self.name.text().trim().to_owned(),
            engine: self.engine,
            scope: self.scope.clone(),
            host: non_empty_owned(self.host.text()),
            port: parse_port(self.port.text()).or_else(|| self.engine.default_port()),
            database: non_empty_owned(self.database.text()),
            file_path: None,
            username: non_empty_owned(self.username.text()),
            environment: self.environment,
            read_only: self.read_only,
            ssl: SslConfig {
                mode: self.ssl_mode,
                ca_cert: non_empty_owned(self.ca_cert.text()).map(PathBuf::from),
                client_cert: non_empty_owned(self.client_cert.text()).map(PathBuf::from),
                client_key: non_empty_owned(self.client_key.text()).map(PathBuf::from),
            },
            ssh: SshTunnelConfig {
                enabled: self.ssh_enabled,
                host: self.ssh_host.text().trim().to_owned(),
                port: parse_port(self.ssh_port.text()).unwrap_or(22),
                username: self.ssh_user.text().trim().to_owned(),
                auth_method: self.ssh_auth_method,
                private_key_path: non_empty_owned(self.ssh_key_path.text()).map(PathBuf::from),
            },
            password_storage: self.password_storage,
            secret_ref,
        }
    }
}

fn cycle_slice<T: Copy + PartialEq>(items: &[T], current: T, delta: isize) -> T {
    let len = items.len();
    let pos = items.iter().position(|&item| item == current).unwrap_or(0);
    let step = delta.unsigned_abs() % len;
    let next = if delta >= 0 {
        (pos + step) % len
    } else {
        (pos + len - step) % len
    };
    items[next]
}

fn parse_port(raw: &str) -> Option<u16> {
    let port: u16 = raw.trim().parse().ok()?;
    (port >= 1).then_some(port)
}

fn non_empty_owned(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn masked_text_input(
    state: &TextInputState,
    focused: bool,
    revealed: bool,
    invalid: bool,
    placeholder: &str,
) -> TextInput {
    let input = if revealed {
        if focused {
            TextInput::editing(state)
        } else {
            TextInput::new(state.text())
        }
    } else {
        let (before, after) = state.split_at_cursor();
        let before_mask = "•".repeat(before.chars().count());
        let after_mask = "•".repeat(after.chars().count());
        if focused {
            TextInput {
                before_caret: before_mask,
                after_caret: after_mask,
                placeholder: String::new(),
                focused: true,
                invalid: false,
                selected: state.is_all_selected(),
            }
        } else {
            let full_mask = format!("{before_mask}{after_mask}");
            TextInput::new(full_mask)
        }
    };
    input.placeholder(placeholder).invalid(invalid)
}

fn slugify_data_source_id(base: &str, existing: &[String]) -> DataSourceId {
    let mut slug: String = base
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() {
                ch.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    while slug.contains("--") {
        slug = slug.replace("--", "-");
    }
    let slug = slug.trim_matches('-');
    let base_slug = if slug.is_empty() { "datasource" } else { slug };
    if !existing.iter().any(|id| id == base_slug) {
        return DataSourceId(base_slug.to_owned());
    }
    for n in 2..10_000 {
        let candidate = format!("{base_slug}-{n}");
        if !existing.iter().any(|id| id == &candidate) {
            return DataSourceId(candidate);
        }
    }
    DataSourceId(format!("{base_slug}-custom"))
}

// ---------------------------------------------------------------------------
// WorkspaceShell GPUI integration & rendering
// ---------------------------------------------------------------------------

impl WorkspaceShell {
    /// Opens the `+ Add Data Source` modal (`existing = None`) or `Data Source Properties` (`Some(id)`).
    pub(crate) fn open_add_data_source_modal(
        &mut self,
        existing: Option<&DataSourceId>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.close_completion_popup(cx);
        self.close_context_menu(cx);
        self.close_project_options(cx);
        self.ex_line = None;
        self.keymap.reset();
        self.chord_hint = None;

        let mut modal = existing
            .and_then(|id| self.db_explorer.source_config(id))
            .map_or_else(
                AddDataSourceModal::new_create,
                AddDataSourceModal::from_existing,
            );
        if let Some(active_pid) = self.db_explorer.active_project() {
            modal.set_active_project_id(Some(active_pid.to_owned()));
        }
        self.add_source_modal = Some(modal);
        window.focus(&self.focus_handle);
        cx.notify();
    }

    pub(super) fn close_add_data_source_modal(
        &mut self,
        cancel_test_id: Option<u64>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if let Some(request_id) = cancel_test_id {
            self.dispatch_database_command(
                DatabaseCommand::CancelTestConnection { request_id },
                window,
                cx,
            );
        }
        self.add_source_modal = None;
        cx.notify();
    }

    pub(crate) fn handle_add_source_modal_key(
        &mut self,
        keystroke: &Keystroke,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        let Some(modal) = self.add_source_modal.as_mut() else {
            return false;
        };
        match modal.handle_key(keystroke) {
            AddSourceKeyOutcome::Consumed => {
                cx.notify();
            }
            AddSourceKeyOutcome::Submit => {
                self.submit_add_data_source_modal(window, cx);
            }
            AddSourceKeyOutcome::Close { cancel_test_id } => {
                self.close_add_data_source_modal(cancel_test_id, window, cx);
            }
            AddSourceKeyOutcome::CopyToClipboard { text } => {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
                cx.notify();
            }
            AddSourceKeyOutcome::PasteFromClipboard => {
                if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text())
                    && let Some(modal) = self.add_source_modal.as_mut()
                {
                    modal.paste_text(&text);
                }
                cx.notify();
            }
        }
        true
    }

    fn submit_add_data_source_modal(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let existing_ids: Vec<String> = self
            .db_explorer
            .sources()
            .iter()
            .map(|s| s.summary.config.id.0.clone())
            .collect();
        let Some(modal) = self.add_source_modal.as_mut() else {
            return;
        };
        let is_edit = matches!(modal.mode(), ModalMode::Edit(_));
        let base_label = modal
            .build_draft_config(DataSourceId("draft".to_owned()))
            .effective_name();
        let Ok((config, secrets)) =
            modal.build_config_and_secrets(|| slugify_data_source_id(&base_label, &existing_ids))
        else {
            cx.notify();
            return;
        };

        let existing_status = self
            .db_explorer
            .source_status(&config.id)
            .cloned()
            .unwrap_or_default();
        self.db_explorer
            .upsert_source(crate::database::DataSourceSummary {
                config: config.clone(),
                status: existing_status,
            });
        self.add_source_modal = None;
        self.dispatch_database_command(
            DatabaseCommand::SaveDataSource {
                config,
                secrets,
                is_edit,
            },
            window,
            cx,
        );
        cx.notify();
    }

    fn trigger_test_connection(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let Some(modal) = self.add_source_modal.as_mut() else {
            return;
        };
        if let Some(cancel_cmd) = modal.cancel_test() {
            self.dispatch_database_command(cancel_cmd, window, cx);
            cx.notify();
            return;
        }
        let req_id = self.next_db_test_request_id;
        self.next_db_test_request_id = self.next_db_test_request_id.wrapping_add(1);
        if let Ok(cmd) = modal.begin_test(req_id) {
            self.dispatch_database_command(cmd, window, cx);
        }
        cx.notify();
    }

    fn browse_path_for_modal(target: BrowsePathField, cx: &mut Context<'_, Self>) {
        let prompt = match target {
            BrowsePathField::SqliteFile => "Select SQLite Database File",
            BrowsePathField::CaCert => "Select CA Certificate (PEM)",
            BrowsePathField::ClientCert => "Select Client Certificate (PEM)",
            BrowsePathField::ClientKey => "Select Client Private Key (PEM)",
            BrowsePathField::SshKeyPath => "Select SSH Private Key",
        };
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(prompt.into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = picked.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            drop(this.update(cx, |this, cx| {
                if let Some(modal) = this.add_source_modal.as_mut() {
                    modal.apply_browsed_path(target, &path);
                    cx.notify();
                }
            }));
        })
        .detach();
    }

    /// Renders the centered `+ Add Data Source` / `Data Source Properties` modal overlay.
    #[allow(
        clippy::too_many_lines,
        reason = "single modal overlay tree combining header, tabs, form fields, test banner, and footer"
    )]
    pub(crate) fn render_add_data_source_overlay(
        &self,
        cx: &Context<'_, Self>,
    ) -> Option<Stateful<Div>> {
        let modal = self.add_source_modal.as_ref()?;
        let theme = cx.global::<KovaTheme>();
        let cp = ControlPalette::from_theme(theme);
        let backdrop = hsla_from_rgba(theme.surfaces().overlay);
        let elevated = hsla_from_rgba(theme.surfaces().elevated);
        let border_strong = hsla_from_rgba(theme.borders().strong);
        let border_subtle = hsla_from_rgba(theme.borders().subtle);
        let tab_indicator = hsla_from_rgba(theme.borders().tab_indicator);

        let title = match modal.mode() {
            ModalMode::Create => "Add Data Source",
            ModalMode::Edit(_) => "Data Source Properties",
        };

        let header = div()
            .h(px(44.0))
            .flex_none()
            .px(px(16.0))
            .flex()
            .items_center()
            .justify_between()
            .border_b_1()
            .border_color(border_subtle)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(render_header_database_icon(cp.text_secondary))
                    .child(
                        div()
                            .text_size(px(13.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(cp.text)
                            .child(title),
                    ),
            )
            .child(
                div()
                    .id("db-modal-close")
                    .w(px(24.0))
                    .h(px(24.0))
                    .rounded(px(5.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(12.0))
                    .text_color(cp.text_muted)
                    .cursor_pointer()
                    .hover(|s| s.bg(cp.hover).text_color(cp.text))
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        let cancel_id = this.add_source_modal.as_ref().and_then(|m| {
                            if let TestConnectionState::Testing { request_id } = m.test_state() {
                                Some(request_id)
                            } else {
                                None
                            }
                        });
                        this.close_add_data_source_modal(cancel_id.copied(), window, cx);
                    }))
                    .child(crate::dock::project_icons::vector_icon(
                        12.0,
                        12.0,
                        move |ox, oy, window| {
                            crate::dock::project_icons::stroke_segments(
                                window,
                                1.35,
                                cp.text_muted,
                                &[&[(2.8, 2.8), (9.2, 9.2)], &[(9.2, 2.8), (2.8, 9.2)]],
                                ox,
                                oy,
                            );
                        },
                    )),
            );

        let mut engine_bar = div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .px(px(16.0))
            .pt(px(12.0));
        for engine in DbEngine::ALL {
            let active = modal.engine() == engine;
            let mut pill = div()
                .id(SharedString::from(format!(
                    "db-engine-{}",
                    engine.display_name()
                )))
                .flex_1()
                .h(px(30.0))
                .px(px(10.0))
                .rounded(px(6.0))
                .border_1()
                .flex()
                .items_center()
                .justify_center()
                .gap(px(6.0))
                .text_size(px(12.0))
                .font_weight(if active {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::MEDIUM
                })
                .cursor_pointer()
                .on_click(cx.listener(move |this, _: &ClickEvent, _window, cx| {
                    if let Some(m) = this.add_source_modal.as_mut() {
                        m.select_engine(engine);
                        cx.notify();
                    }
                }))
                .child(crate::database::explorer::render_engine_icon(engine, theme))
                .child(engine.display_name());
            pill = if active {
                pill.bg(cp.primary.subtle_bg)
                    .border_color(tab_indicator)
                    .text_color(cp.text)
            } else {
                pill.bg(cp.input)
                    .border_color(border_subtle)
                    .text_color(cp.text_secondary)
                    .hover(|s| s.bg(cp.hover).text_color(cp.text))
            };
            engine_bar = engine_bar.child(pill);
        }

        let tab_btn = |tab: AddSourceTab, label: &'static str, enabled: bool| {
            let active = modal.active_tab() == tab;
            let mut el = div()
                .id(SharedString::from(format!("db-modal-tab-{label}")))
                .px(px(10.0))
                .py(px(6.0))
                .text_size(px(12.0))
                .font_weight(if active {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::NORMAL
                })
                .border_b_2()
                .border_color(if active {
                    tab_indicator
                } else {
                    gpui::transparent_black()
                })
                .text_color(if !enabled {
                    cp.text_muted
                } else if active {
                    cp.text
                } else {
                    cp.text_secondary
                })
                .child(label);
            if enabled {
                el = el
                    .cursor_pointer()
                    .hover(|s| s.text_color(cp.text))
                    .on_click(cx.listener(move |this, _: &ClickEvent, _window, cx| {
                        if let Some(m) = this.add_source_modal.as_mut() {
                            m.set_tab(tab);
                            cx.notify();
                        }
                    }));
            } else {
                el = el.opacity(0.45);
            }
            el
        };

        let tabs_row = div()
            .flex()
            .items_center()
            .gap(px(4.0))
            .px(px(16.0))
            .pt(px(8.0))
            .border_b_1()
            .border_color(border_subtle)
            .child(tab_btn(AddSourceTab::General, "General", true))
            .child(tab_btn(
                AddSourceTab::SshSsl,
                "SSH / SSL",
                !modal.engine().is_file_based(),
            ));

        let body = match modal.active_tab() {
            AddSourceTab::General => {
                Self::render_add_source_general_tab(modal, &cp, border_strong, cx)
            }
            AddSourceTab::SshSsl => {
                Self::render_add_source_ssh_ssl_tab(modal, &cp, border_subtle, border_strong, cx)
            }
        };

        let url_preview = div()
            .mx(px(16.0))
            .mt(px(4.0))
            .px(px(8.0))
            .py(px(6.0))
            .rounded(px(5.0))
            .bg(cp.input)
            .border_1()
            .border_color(border_subtle)
            .font_family(SharedString::from("JetBrains Mono"))
            .text_size(px(11.0))
            .text_color(cp.text_muted)
            .overflow_hidden()
            .whitespace_nowrap()
            .child(modal.build_preview_url());

        let test_banner = render_test_connection_banner(modal.test_state(), &cp, cx);

        let is_testing = matches!(modal.test_state(), TestConnectionState::Testing { .. });
        let test_label = if is_testing {
            "Cancel Test"
        } else {
            "Test Connection"
        };
        let can_save = modal.validate().is_empty();

        let footer = div()
            .h(px(52.0))
            .flex_none()
            .px(px(16.0))
            .flex()
            .items_center()
            .justify_between()
            .border_t_1()
            .border_color(border_subtle)
            .child(
                Button::new(test_label, PluginVariant::Muted)
                    .render("db-modal-test", &cp)
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.trigger_test_connection(window, cx);
                    })),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        Button::ghost("Cancel", PluginVariant::Muted)
                            .render("db-modal-cancel", &cp)
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                let cancel_id = this.add_source_modal.as_ref().and_then(|m| {
                                    if let TestConnectionState::Testing { request_id } =
                                        m.test_state()
                                    {
                                        Some(request_id)
                                    } else {
                                        None
                                    }
                                });
                                this.close_add_data_source_modal(cancel_id.copied(), window, cx);
                            })),
                    )
                    .child(
                        Button::new(
                            "Save",
                            if can_save {
                                PluginVariant::Primary
                            } else {
                                PluginVariant::Muted
                            },
                        )
                        .render("db-modal-save", &cp)
                        .on_click(cx.listener(
                            |this, _: &ClickEvent, window, cx| {
                                this.submit_add_data_source_modal(window, cx);
                            },
                        )),
                    ),
            );

        let mut card = div()
            .id("add-data-source-modal")
            .w(px(MODAL_WIDTH_PX))
            .max_h(px(MODAL_MAX_HEIGHT_PX))
            .flex()
            .flex_col()
            .rounded(px(12.0))
            .bg(elevated)
            .border_1()
            .border_color(border_strong)
            .shadow_lg()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _window, cx| {
                    cx.stop_propagation();
                    if let Some(m) = this.add_source_modal.as_mut()
                        && m.close_dropdown()
                    {
                        cx.notify();
                    }
                }),
            )
            .child(header)
            .child(engine_bar)
            .child(tabs_row)
            .child(body)
            .child(url_preview);

        if let Some(banner) = test_banner {
            card = card.child(banner);
        }
        card = card.child(footer);

        Some(
            div()
                .id("add-data-source-overlay")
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
                        .id("add-data-source-backdrop")
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, window, cx| {
                                cx.stop_propagation();
                                let cancel_id = this.add_source_modal.as_ref().and_then(|m| {
                                    if let TestConnectionState::Testing { request_id } =
                                        m.test_state()
                                    {
                                        Some(request_id)
                                    } else {
                                        None
                                    }
                                });
                                this.close_add_data_source_modal(cancel_id.copied(), window, cx);
                            }),
                        ),
                )
                .child(card),
        )
    }

    #[allow(
        clippy::too_many_lines,
        reason = "form layout for the General tab of AddDataSourceModal"
    )]
    fn render_add_source_general_tab(
        modal: &AddDataSourceModal,
        cp: &ControlPalette,
        border_strong: gpui::Hsla,
        cx: &Context<'_, Self>,
    ) -> Div {
        let mut form = div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .px(px(16.0))
            .py(px(12.0));

        // Row 1: Name + Environment + Read-only
        let env_wrap = render_select_field(
            modal,
            (
                OpenSelectDropdown::Environment,
                "db-field-env",
                modal.environment.display_name().to_owned(),
                120.0,
            ),
            || {
                EnvironmentTag::ALL
                    .into_iter()
                    .map(|env_tag| {
                        SelectInput::option_row(
                            SharedString::from(format!("db-env-opt-{}", env_tag.display_name())),
                            env_tag.display_name(),
                            modal.environment == env_tag,
                            cp,
                        )
                        .on_click(cx.listener(
                            move |this, _: &ClickEvent, _window, cx| {
                                if let Some(m) = this.add_source_modal.as_mut() {
                                    m.environment = env_tag;
                                    m.open_dropdown = None;
                                    cx.notify();
                                }
                            },
                        ))
                    })
                    .collect()
            },
            cp,
            border_strong,
            cx,
        );

        let ro_toggle = ToggleSwitch {
            on: modal.read_only,
            focused: modal.focused_field() == AddSourceField::ReadOnly,
        }
        .render("db-field-readonly", cp)
        .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
            if let Some(m) = this.add_source_modal.as_mut() {
                m.focused_field = AddSourceField::ReadOnly;
                m.read_only = !m.read_only;
                cx.notify();
            }
        }));

        form = form.child(
            div()
                .flex()
                .items_end()
                .gap(px(10.0))
                .child(div().flex_1().child(render_text_field_row(
                    modal,
                    (
                        AddSourceField::Name,
                        "Name",
                        "Optional (e.g. prod-orders)",
                        236.0,
                    ),
                    cp,
                    cx,
                )))
                .child(field_column("Environment", env_wrap, cp))
                .child(field_column("Read-only", ro_toggle, cp)),
        );

        let is_global = matches!(modal.scope, ConnectionScope::Global);
        let project_scope_target = modal
            .active_project_id
            .clone()
            .or_else(|| modal.scope.project_id().map(str::to_owned));
        let seg_item = |id: &'static str, label: &'static str, selected: bool| {
            div()
                .id(id)
                .h(px(22.0))
                .px(px(10.0))
                .rounded(px(4.0))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(11.5))
                .font_weight(if selected {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::NORMAL
                })
                .bg(if selected {
                    cp.elevated
                } else {
                    gpui::transparent_black()
                })
                .text_color(if selected { cp.text } else { cp.text_muted })
                .cursor_pointer()
                .hover(|s| s.text_color(cp.text))
                .child(label)
        };
        let mut scope_row = div()
            .h(px(28.0))
            .p(px(2.0))
            .rounded(px(6.0))
            .bg(cp.input)
            .border_1()
            .border_color(border_strong)
            .flex()
            .items_center()
            .gap(px(2.0))
            .child(
                seg_item("db-scope-global", "Global", is_global).on_click(cx.listener(
                    |this, _: &ClickEvent, _window, cx| {
                        if let Some(m) = this.add_source_modal.as_mut() {
                            m.set_scope(ConnectionScope::Global);
                            cx.notify();
                        }
                    },
                )),
            );
        if let Some(pid) = project_scope_target {
            scope_row = scope_row.child(
                seg_item("db-scope-project", "Project", !is_global).on_click(cx.listener(
                    move |this, _: &ClickEvent, _window, cx| {
                        if let Some(m) = this.add_source_modal.as_mut() {
                            m.set_scope(ConnectionScope::Project {
                                project_id: pid.clone(),
                            });
                            cx.notify();
                        }
                    },
                )),
            );
        }
        form = form.child(field_column("Scope", div().flex().child(scope_row), cp));

        if modal.engine().is_file_based() {
            let file_input = render_text_field_widget(
                modal,
                AddSourceField::FilePath,
                "/path/to/database.sqlite or :memory:",
                440.0,
                cp,
                cx,
            );
            let err = modal.validation_errors().get(&AddSourceField::FilePath);
            form = form.child(field_column_with_error(
                "Database File Path",
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(file_input)
                    .child(
                        Button::new("Browse…", PluginVariant::Muted)
                            .render("db-browse-sqlite", cp)
                            .on_click(cx.listener(|_this, _: &ClickEvent, _window, cx| {
                                Self::browse_path_for_modal(BrowsePathField::SqliteFile, cx);
                            })),
                    ),
                err.map(String::as_str),
                cp,
            ));
            return form;
        }

        // Network Host + Port (`flex_1` + `110 px`)
        let host_col = div().flex_1().child(render_text_field_row(
            modal,
            (AddSourceField::Host, "Host", "localhost", 420.0),
            cp,
            cx,
        ));
        let port_err = modal.validation_errors().get(&AddSourceField::Port);
        let port_focused = modal.focused_field() == AddSourceField::Port;
        let port_widget = NumericInput {
            field: text_input_from_state(&modal.port, port_focused, port_err.is_some(), "5432"),
            unit: None,
        }
        .render("db-field-port", cp)
        .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
            if let Some(m) = this.add_source_modal.as_mut() {
                m.focus_field(AddSourceField::Port);
                cx.notify();
            }
        }));
        let port_col =
            field_column_with_error("Port", port_widget, port_err.map(String::as_str), cp);
        form = form.child(
            div()
                .flex()
                .items_start()
                .gap(px(10.0))
                .child(host_col)
                .child(port_col),
        );

        // Database + User
        form = form.child(
            div()
                .flex()
                .items_start()
                .gap(px(10.0))
                .child(div().flex_1().child(render_text_field_row(
                    modal,
                    (AddSourceField::Database, "Database", "orders_prod", 268.0),
                    cp,
                    cx,
                )))
                .child(div().flex_1().child(render_text_field_row(
                    modal,
                    (AddSourceField::Username, "User", "postgres", 268.0),
                    cp,
                    cx,
                ))),
        );

        // Password + Show/Hide + Password storage
        let pass_focused = modal.focused_field() == AddSourceField::Password;
        let pass_input = masked_text_input(
            &modal.password,
            pass_focused,
            modal.show_password,
            false,
            "••••••••",
        )
        .render("db-field-password", 240.0, cp)
        .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
            if let Some(m) = this.add_source_modal.as_mut() {
                m.focus_field(AddSourceField::Password);
                cx.notify();
            }
        }));
        let eye_btn = Button::ghost(
            if modal.show_password { "Hide" } else { "Show" },
            PluginVariant::Muted,
        )
        .render("db-toggle-password", cp)
        .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
            if let Some(m) = this.add_source_modal.as_mut() {
                m.show_password = !m.show_password;
                cx.notify();
            }
        }));

        let store_wrap = render_select_field(
            modal,
            (
                OpenSelectDropdown::PasswordStorage,
                "db-field-password-storage",
                modal.password_storage.display_name().to_owned(),
                210.0,
            ),
            || {
                PasswordStorage::ALL
                    .into_iter()
                    .map(|policy| {
                        SelectInput::option_row(
                            SharedString::from(format!("db-store-opt-{}", policy.display_name())),
                            policy.display_name(),
                            modal.password_storage == policy,
                            cp,
                        )
                        .on_click(cx.listener(
                            move |this, _: &ClickEvent, _window, cx| {
                                if let Some(m) = this.add_source_modal.as_mut() {
                                    m.password_storage = policy;
                                    m.open_dropdown = None;
                                    cx.notify();
                                }
                            },
                        ))
                    })
                    .collect()
            },
            cp,
            border_strong,
            cx,
        );

        form.child(
            div()
                .flex()
                .items_end()
                .gap(px(10.0))
                .child(field_column(
                    "Password",
                    div()
                        .flex()
                        .items_center()
                        .gap(px(4.0))
                        .child(pass_input)
                        .child(eye_btn),
                    cp,
                ))
                .child(field_column("Save Password", store_wrap, cp)),
        )
    }

    #[allow(
        clippy::too_many_lines,
        reason = "form layout for the SSH / SSL tab of AddDataSourceModal"
    )]
    fn render_add_source_ssh_ssl_tab(
        modal: &AddDataSourceModal,
        cp: &ControlPalette,
        border_subtle: gpui::Hsla,
        border_strong: gpui::Hsla,
        cx: &Context<'_, Self>,
    ) -> Div {
        let mut form = div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .px(px(16.0))
            .py(px(12.0));

        // SSL Mode selector
        let ssl_wrap = render_select_field(
            modal,
            (
                OpenSelectDropdown::SslMode,
                "db-field-ssl-mode",
                modal.ssl_mode.display_name().to_owned(),
                200.0,
            ),
            || {
                SslMode::ALL
                    .into_iter()
                    .map(|mode| {
                        SelectInput::option_row(
                            SharedString::from(format!("db-ssl-opt-{}", mode.display_name())),
                            mode.display_name(),
                            modal.ssl_mode == mode,
                            cp,
                        )
                        .on_click(cx.listener(
                            move |this, _: &ClickEvent, _window, cx| {
                                if let Some(m) = this.add_source_modal.as_mut() {
                                    m.ssl_mode = mode;
                                    m.open_dropdown = None;
                                    m.ensure_valid_focus();
                                    cx.notify();
                                }
                            },
                        ))
                    })
                    .collect()
            },
            cp,
            border_strong,
            cx,
        );
        form = form.child(field_column("SSL Mode", ssl_wrap, cp));

        if modal.ssl_mode != SslMode::Disable {
            form = form
                .child(render_browse_path_row(
                    modal,
                    (
                        AddSourceField::CaCert,
                        BrowsePathField::CaCert,
                        "CA Certificate (optional)",
                        "/path/to/ca.pem",
                    ),
                    cp,
                    cx,
                ))
                .child(
                    div()
                        .flex()
                        .items_start()
                        .gap(px(10.0))
                        .child(div().flex_1().child(render_browse_path_row(
                            modal,
                            (
                                AddSourceField::ClientCert,
                                BrowsePathField::ClientCert,
                                "Client Cert",
                                "/path/to/client.crt",
                            ),
                            cp,
                            cx,
                        )))
                        .child(div().flex_1().child(render_browse_path_row(
                            modal,
                            (
                                AddSourceField::ClientKey,
                                BrowsePathField::ClientKey,
                                "Client Key",
                                "/path/to/client.key",
                            ),
                            cp,
                            cx,
                        ))),
                );
        }

        // SSH Tunnel divider + toggle
        let ssh_toggle = ToggleSwitch {
            on: modal.ssh_enabled,
            focused: modal.focused_field() == AddSourceField::SshEnabled,
        }
        .render("db-field-ssh-enabled", cp)
        .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
            if let Some(m) = this.add_source_modal.as_mut() {
                m.focused_field = AddSourceField::SshEnabled;
                m.ssh_enabled = !m.ssh_enabled;
                m.ensure_valid_focus();
                cx.notify();
            }
        }));

        form = form.child(
            div()
                .pt(px(6.0))
                .border_t_1()
                .border_color(border_subtle)
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(12.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(cp.text)
                        .child("Use SSH tunnel"),
                )
                .child(ssh_toggle),
        );

        if modal.ssh_enabled {
            let ssh_port_err = modal.validation_errors().get(&AddSourceField::SshPort);
            let ssh_port_widget = NumericInput {
                field: text_input_from_state(
                    &modal.ssh_port,
                    modal.focused_field() == AddSourceField::SshPort,
                    ssh_port_err.is_some(),
                    "22",
                ),
                unit: None,
            }
            .render("db-field-ssh-port", cp)
            .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                if let Some(m) = this.add_source_modal.as_mut() {
                    m.focus_field(AddSourceField::SshPort);
                    cx.notify();
                }
            }));

            form = form.child(
                div()
                    .flex()
                    .items_start()
                    .gap(px(10.0))
                    .child(div().flex_1().child(render_text_field_row(
                        modal,
                        (
                            AddSourceField::SshHost,
                            "SSH Host",
                            "bastion.internal",
                            420.0,
                        ),
                        cp,
                        cx,
                    )))
                    .child(field_column_with_error(
                        "SSH Port",
                        ssh_port_widget,
                        ssh_port_err.map(String::as_str),
                        cp,
                    )),
            );

            let auth_wrap = render_select_field(
                modal,
                (
                    OpenSelectDropdown::SshAuthMethod,
                    "db-field-ssh-auth",
                    modal.ssh_auth_method.display_name().to_owned(),
                    230.0,
                ),
                || {
                    SshAuthMethod::ALL
                        .into_iter()
                        .map(|method| {
                            SelectInput::option_row(
                                SharedString::from(format!(
                                    "db-ssh-auth-{}",
                                    method.display_name()
                                )),
                                method.display_name(),
                                modal.ssh_auth_method == method,
                                cp,
                            )
                            .on_click(cx.listener(
                                move |this, _: &ClickEvent, _window, cx| {
                                    if let Some(m) = this.add_source_modal.as_mut() {
                                        m.ssh_auth_method = method;
                                        m.open_dropdown = None;
                                        m.ensure_valid_focus();
                                        cx.notify();
                                    }
                                },
                            ))
                        })
                        .collect()
                },
                cp,
                border_strong,
                cx,
            );

            form = form.child(
                div()
                    .flex()
                    .items_start()
                    .gap(px(10.0))
                    .child(div().flex_1().child(render_text_field_row(
                        modal,
                        (AddSourceField::SshUser, "SSH User", "ubuntu", 300.0),
                        cp,
                        cx,
                    )))
                    .child(field_column("Auth method", auth_wrap, cp)),
            );

            match modal.ssh_auth_method {
                SshAuthMethod::KeyPair => {
                    form = form
                        .child(render_browse_path_row(
                            modal,
                            (
                                AddSourceField::SshKeyPath,
                                BrowsePathField::SshKeyPath,
                                "Private Key Path",
                                "~/.ssh/id_ed25519",
                            ),
                            cp,
                            cx,
                        ))
                        .child(field_column(
                            "Passphrase (optional)",
                            masked_text_input(
                                &modal.ssh_passphrase,
                                modal.focused_field() == AddSourceField::SshPassphrase,
                                modal.show_ssh_secret,
                                false,
                                "••••••••",
                            )
                            .render("db-field-ssh-passphrase", 320.0, cp)
                            .on_click(cx.listener(
                                |this, _: &ClickEvent, _window, cx| {
                                    if let Some(m) = this.add_source_modal.as_mut() {
                                        m.focus_field(AddSourceField::SshPassphrase);
                                        cx.notify();
                                    }
                                },
                            )),
                            cp,
                        ));
                }
                SshAuthMethod::Password => {
                    form = form.child(field_column(
                        "SSH Password",
                        masked_text_input(
                            &modal.ssh_password,
                            modal.focused_field() == AddSourceField::SshPassword,
                            modal.show_ssh_secret,
                            false,
                            "••••••••",
                        )
                        .render("db-field-ssh-password", 320.0, cp)
                        .on_click(cx.listener(
                            |this, _: &ClickEvent, _window, cx| {
                                if let Some(m) = this.add_source_modal.as_mut() {
                                    m.focus_field(AddSourceField::SshPassword);
                                    cx.notify();
                                }
                            },
                        )),
                        cp,
                    ));
                }
                SshAuthMethod::Agent => {}
            }
        }

        form
    }
}

fn render_select_dropdown_menu(
    width_px: f32,
    options: impl IntoIterator<Item = Stateful<Div>>,
    cp: &ControlPalette,
    border_strong: gpui::Hsla,
) -> gpui::Deferred {
    let mut menu = div()
        .w(px(width_px))
        .p(px(4.0))
        .flex()
        .flex_col()
        .gap(px(2.0))
        .rounded(px(6.0))
        .bg(cp.elevated)
        .border_1()
        .border_color(border_strong)
        .shadow_md()
        .occlude()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
    for option in options {
        menu = menu.child(option);
    }
    gpui::deferred(
        gpui::anchored()
            .snap_to_window_with_margin(px(8.0))
            .offset(gpui::point(px(0.0), px(28.0)))
            .child(menu),
    )
    .with_priority(1)
}

fn render_select_field(
    modal: &AddDataSourceModal,
    spec: (OpenSelectDropdown, &'static str, String, f32),
    build_options: impl FnOnce() -> Vec<Stateful<Div>>,
    cp: &ControlPalette,
    border_strong: gpui::Hsla,
    cx: &Context<'_, WorkspaceShell>,
) -> Div {
    let (dropdown, trigger_id, label, width_px) = spec;
    let field = AddDataSourceModal::field_for_dropdown(dropdown);
    let open = modal.open_dropdown() == Some(dropdown);
    let mut wrap = div().relative().child(
        SelectInput {
            label,
            focused: modal.focused_field() == field,
            open,
        }
        .render(trigger_id, cp)
        .w(px(width_px))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(move |this, _: &ClickEvent, _window, cx| {
            if let Some(m) = this.add_source_modal.as_mut() {
                m.toggle_dropdown(dropdown);
                cx.notify();
            }
        })),
    );
    if open {
        wrap = wrap.child(render_select_dropdown_menu(
            width_px,
            build_options(),
            cp,
            border_strong,
        ));
    }
    wrap
}

fn render_text_field_row(
    modal: &AddDataSourceModal,
    spec: (AddSourceField, &'static str, &'static str, f32),
    cp: &ControlPalette,
    cx: &Context<'_, WorkspaceShell>,
) -> Div {
    let (field, label, placeholder, width_px) = spec;
    let err = modal.validation_errors().get(&field).map(String::as_str);
    let widget = render_text_field_widget(modal, field, placeholder, width_px, cp, cx);
    field_column_with_error(label, widget, err, cp)
}

fn render_text_field_widget(
    modal: &AddDataSourceModal,
    field: AddSourceField,
    placeholder: &'static str,
    width_px: f32,
    cp: &ControlPalette,
    cx: &Context<'_, WorkspaceShell>,
) -> Stateful<Div> {
    let focused = modal.focused_field() == field;
    let invalid = modal.validation_errors().contains_key(&field);
    let state = modal.text_state(field);
    let input = match state {
        Some(s) => text_input_from_state(s, focused, invalid, placeholder),
        None => TextInput::new(""),
    };
    input
        .render(
            SharedString::from(format!("db-field-{field:?}")),
            width_px,
            cp,
        )
        .w_full()
        .on_click(cx.listener(move |this, _: &ClickEvent, _window, cx| {
            if let Some(m) = this.add_source_modal.as_mut() {
                m.focus_field(field);
                cx.notify();
            }
        }))
}

fn render_browse_path_row(
    modal: &AddDataSourceModal,
    spec: (AddSourceField, BrowsePathField, &'static str, &'static str),
    cp: &ControlPalette,
    cx: &Context<'_, WorkspaceShell>,
) -> Div {
    let (field, browse, label, placeholder) = spec;
    let err = modal.validation_errors().get(&field).map(String::as_str);
    let widget = render_text_field_widget(modal, field, placeholder, 180.0, cp, cx);
    field_column_with_error(
        label,
        div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .child(div().flex_1().child(widget))
            .child(
                Button::new("Browse…", PluginVariant::Muted)
                    .render(SharedString::from(format!("db-browse-{field:?}")), cp)
                    .on_click(cx.listener(move |_this, _: &ClickEvent, _window, cx| {
                        WorkspaceShell::browse_path_for_modal(browse, cx);
                    })),
            ),
        err,
        cp,
    )
}

fn text_input_from_state(
    state: &TextInputState,
    focused: bool,
    invalid: bool,
    placeholder: &str,
) -> TextInput {
    let base = if focused {
        TextInput::editing(state)
    } else {
        TextInput::new(state.text())
    };
    base.placeholder(placeholder).invalid(invalid)
}

fn field_column(label: &'static str, child: impl gpui::IntoElement, cp: &ControlPalette) -> Div {
    field_column_with_error(label, child, None, cp)
}

fn field_column_with_error(
    label: &'static str,
    child: impl gpui::IntoElement,
    error: Option<&str>,
    cp: &ControlPalette,
) -> Div {
    let mut col = div()
        .flex()
        .flex_col()
        .gap(px(4.0))
        .child(
            div()
                .text_size(px(11.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(cp.text_secondary)
                .child(label),
        )
        .child(child);
    if let Some(err) = error {
        col = col.child(
            div()
                .text_size(px(10.5))
                .text_color(cp.error)
                .child(err.to_owned()),
        );
    }
    col
}

fn render_test_connection_banner(
    state: &TestConnectionState,
    cp: &ControlPalette,
    cx: &Context<'_, WorkspaceShell>,
) -> Option<Div> {
    match state {
        TestConnectionState::Idle => None,
        TestConnectionState::Testing { .. } => Some(
            div()
                .mx(px(16.0))
                .mt(px(6.0))
                .px(px(10.0))
                .py(px(6.0))
                .rounded(px(5.0))
                .bg(cp.muted.subtle_bg)
                .border_1()
                .border_color(cp.muted.border)
                .text_size(px(11.5))
                .text_color(cp.text_secondary)
                .child("Testing connection…"),
        ),
        TestConnectionState::Succeeded {
            server_version,
            latency_ms,
        } => {
            let ver = server_version.as_deref().unwrap_or("Connected");
            Some(
                div()
                    .mx(px(16.0))
                    .mt(px(6.0))
                    .px(px(10.0))
                    .py(px(6.0))
                    .rounded(px(5.0))
                    .bg(cp.accent.subtle_bg)
                    .border_1()
                    .border_color(cp.accent.border)
                    .text_size(px(11.5))
                    .text_color(cp.accent.subtle_fg)
                    .child(format!("✓ Connected · {ver} ({latency_ms} ms)")),
            )
        }
        TestConnectionState::Failed { summary, detail } => {
            let full_error = detail
                .as_deref()
                .map_or_else(|| summary.clone(), |d| format!("{summary}\n{d}"));
            Some(
                div()
                    .mx(px(16.0))
                    .mt(px(6.0))
                    .px(px(10.0))
                    .py(px(6.0))
                    .rounded(px(5.0))
                    .bg(cp.danger.subtle_bg)
                    .border_1()
                    .border_color(cp.danger.border)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .text_size(px(11.5))
                            .text_color(cp.danger.subtle_fg)
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .child(format!("✕ {summary}")),
                    )
                    .child(
                        Button::ghost("Copy", PluginVariant::Error)
                            .render("db-test-copy-error", cp)
                            .on_click(cx.listener(move |this, _: &ClickEvent, _window, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(
                                    full_error.clone(),
                                ));
                                this.set_notice(
                                    StatusKind::Info,
                                    "Copied connection error details".to_owned(),
                                    cx,
                                );
                            })),
                    ),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::expect_used,
        clippy::unwrap_used,
        reason = "unit tests assert deterministic form validation, engine auto-port, and test state"
    )]

    use gpui::Modifiers;

    use super::*;

    fn key(name: &str) -> Keystroke {
        Keystroke {
            modifiers: Modifiers::default(),
            key: name.to_owned(),
            key_char: None,
        }
    }

    fn shortcut(name: &str, platform: bool) -> Keystroke {
        Keystroke {
            modifiers: Modifiers {
                platform,
                control: !platform,
                ..Modifiers::default()
            },
            key: name.to_owned(),
            key_char: Some(name.to_owned()),
        }
    }

    fn text_of(modal: &AddDataSourceModal, field: AddSourceField) -> String {
        modal.text_state(field).unwrap().text().to_owned()
    }

    #[test]
    fn clipboard_shortcuts_paste_copy_cut_and_select_all_in_text_fields() {
        // Both Cmd (macOS) and Ctrl (Linux/Windows) variants.
        for platform in [true, false] {
            let mut modal = AddDataSourceModal::new_create();
            for field in [
                AddSourceField::Name,
                AddSourceField::Host,
                AddSourceField::Port,
                AddSourceField::Database,
                AddSourceField::Username,
                AddSourceField::Password,
                AddSourceField::CaCert,
                AddSourceField::SshHost,
                AddSourceField::SshUser,
                AddSourceField::SshKeyPath,
                AddSourceField::SshPassphrase,
            ] {
                modal.focus_field(field);
                assert_eq!(
                    modal.handle_key(&shortcut("v", platform)),
                    AddSourceKeyOutcome::PasteFromClipboard,
                    "{field:?}"
                );
                modal.set_field_text(field, "");
                modal.paste_text("pasted\n");
                assert_eq!(text_of(&modal, field), "pasted", "{field:?}");
            }

            // Cmd+A then paste replaces the whole field (Port marks itself as user-edited).
            modal.focus_field(AddSourceField::Port);
            modal.set_field_text(AddSourceField::Port, "5432");
            modal.port_touched = false;
            assert_eq!(
                modal.handle_key(&shortcut("a", platform)),
                AddSourceKeyOutcome::Consumed
            );
            assert!(
                modal
                    .text_state(AddSourceField::Port)
                    .unwrap()
                    .is_all_selected()
            );
            modal.paste_text(" 15432 ");
            assert_eq!(modal.port_text(), "15432");
            assert!(modal.is_port_touched());

            // Cmd+A then typing replaces the selection too.
            modal.focus_field(AddSourceField::Host);
            modal.set_field_text(AddSourceField::Host, "localhost");
            modal.handle_key(&shortcut("a", platform));
            let mut typed = key("d");
            typed.key_char = Some("d".to_owned());
            modal.handle_key(&typed);
            assert_eq!(text_of(&modal, AddSourceField::Host), "d");

            // Cmd+C copies, Cmd+X copies and clears.
            modal.set_field_text(AddSourceField::Host, "db.internal");
            assert_eq!(
                modal.handle_key(&shortcut("c", platform)),
                AddSourceKeyOutcome::CopyToClipboard {
                    text: "db.internal".to_owned()
                }
            );
            assert_eq!(text_of(&modal, AddSourceField::Host), "db.internal");
            assert_eq!(
                modal.handle_key(&shortcut("x", platform)),
                AddSourceKeyOutcome::CopyToClipboard {
                    text: "db.internal".to_owned()
                }
            );
            assert_eq!(text_of(&modal, AddSourceField::Host), "");
            assert_eq!(
                modal.handle_key(&shortcut("c", platform)),
                AddSourceKeyOutcome::Consumed,
                "empty field copies nothing"
            );

            // Secrets never reach the clipboard and are not cut.
            for field in [
                AddSourceField::Password,
                AddSourceField::SshPassphrase,
                AddSourceField::SshPassword,
            ] {
                modal.focus_field(field);
                modal.set_field_text(field, "s3cret");
                for k in ["c", "x"] {
                    assert_eq!(
                        modal.handle_key(&shortcut(k, platform)),
                        AddSourceKeyOutcome::Consumed,
                        "{field:?} {k}"
                    );
                }
                assert_eq!(text_of(&modal, field), "s3cret");
            }

            // Non-text controls ignore paste.
            modal.focus_field(AddSourceField::ReadOnly);
            assert_eq!(
                modal.handle_key(&shortcut("v", platform)),
                AddSourceKeyOutcome::Consumed
            );
        }
    }

    #[test]
    fn engine_switch_updates_default_port_unless_user_edited_it() {
        let mut modal = AddDataSourceModal::new_create();
        assert_eq!(modal.engine(), DbEngine::PostgreSql);
        assert_eq!(modal.port_text(), "5432");
        assert!(!modal.is_port_touched());

        modal.select_engine(DbEngine::MySql);
        assert_eq!(modal.port_text(), "3306");

        modal.select_engine(DbEngine::PostgreSql);
        assert_eq!(modal.port_text(), "5432");

        // User edits port manually -> switching engine preserves custom port.
        modal.set_field_text(AddSourceField::Port, "15432");
        assert!(modal.is_port_touched());
        modal.select_engine(DbEngine::MariaDb);
        assert_eq!(modal.port_text(), "15432");

        // Switching to SQLite hides SSH/SSL tab and uses General file path.
        modal.set_tab(AddSourceTab::SshSsl);
        modal.select_engine(DbEngine::Sqlite);
        assert_eq!(modal.active_tab(), AddSourceTab::General);
        assert_eq!(
            modal.visible_fields(),
            vec![
                AddSourceField::Name,
                AddSourceField::Environment,
                AddSourceField::ReadOnly,
                AddSourceField::FilePath,
            ]
        );
    }

    #[test]
    fn validation_catches_network_sqlite_ssl_and_ssh_errors() {
        let mut modal = AddDataSourceModal::new_create();
        modal.set_field_text(AddSourceField::Host, "  ");
        modal.set_field_text(AddSourceField::Port, "99999");
        let errs = modal.validate();
        assert!(errs.contains_key(&AddSourceField::Host));
        assert!(errs.contains_key(&AddSourceField::Port));

        // SSL client cert without client key fails validation.
        modal.set_field_text(AddSourceField::Host, "db.internal");
        modal.set_field_text(AddSourceField::Port, "5432");
        modal.ssl_mode = SslMode::VerifyFull;
        modal.set_field_text(AddSourceField::ClientCert, "/etc/ssl/client.crt");
        let errs = modal.validate();
        assert!(errs.contains_key(&AddSourceField::ClientKey));

        // SSH enabled checks host, port, user, and key path.
        modal.set_field_text(AddSourceField::ClientKey, "/etc/ssl/client.key");
        modal.ssh_enabled = true;
        modal.set_field_text(AddSourceField::SshPort, "0");
        modal.set_field_text(AddSourceField::SshKeyPath, "");
        let errs = modal.validate();
        assert!(errs.contains_key(&AddSourceField::SshHost));
        assert!(errs.contains_key(&AddSourceField::SshPort));
        assert!(errs.contains_key(&AddSourceField::SshUser));
        assert!(errs.contains_key(&AddSourceField::SshKeyPath));

        // SQLite requires non-empty file path.
        modal.select_engine(DbEngine::Sqlite);
        let errs = modal.validate();
        assert!(errs.contains_key(&AddSourceField::FilePath));
        modal.set_field_text(AddSourceField::FilePath, ":memory:");
        assert!(modal.validate().is_empty());
    }

    #[test]
    fn preview_url_never_leaks_passwords_and_test_connection_filters_stale_ids() {
        let mut modal = AddDataSourceModal::new_create();
        modal.set_field_text(AddSourceField::Host, "10.0.1.42");
        modal.set_field_text(AddSourceField::Database, "orders_prod");
        modal.set_field_text(AddSourceField::Username, "kova_app");
        modal.set_field_text(AddSourceField::Password, "TopSecretPass!42");
        modal.ssl_mode = SslMode::Require;

        let url = modal.build_preview_url();
        assert_eq!(
            url,
            "postgresql://kova_app@10.0.1.42:5432/orders_prod?sslmode=require"
        );
        assert!(!url.contains("TopSecretPass!42"));

        let cmd = modal
            .begin_test(7)
            .expect("valid configuration starts test");
        assert!(matches!(
            cmd,
            DatabaseCommand::TestConnection { request_id: 7, .. }
        ));
        assert_eq!(
            modal.test_state(),
            &TestConnectionState::Testing { request_id: 7 }
        );

        // Stale reply (request_id = 6) is ignored.
        modal.apply_test_result(
            6,
            Err(ConnectionTestError {
                summary: "stale".to_owned(),
                detail: None,
            }),
        );
        assert_eq!(
            modal.test_state(),
            &TestConnectionState::Testing { request_id: 7 }
        );

        // Matching reply transitions to Succeeded.
        modal.apply_test_result(
            7,
            Ok(ConnectionTestSuccess {
                server_version: Some("PostgreSQL 16.4".to_owned()),
                latency_ms: 14,
            }),
        );
        assert_eq!(
            modal.test_state(),
            &TestConnectionState::Succeeded {
                server_version: Some("PostgreSQL 16.4".to_owned()),
                latency_ms: 14,
            }
        );
    }

    #[test]
    fn keyboard_tab_shift_tab_escape_and_enter_work_deterministically() {
        let mut modal = AddDataSourceModal::new_create();
        assert_eq!(modal.focused_field(), AddSourceField::Host);
        assert_eq!(modal.handle_key(&key("tab")), AddSourceKeyOutcome::Consumed);
        assert_eq!(modal.focused_field(), AddSourceField::Port);

        let shift_tab = Keystroke {
            modifiers: Modifiers {
                shift: true,
                ..Modifiers::default()
            },
            key: "tab".to_owned(),
            key_char: None,
        };
        assert_eq!(modal.handle_key(&shift_tab), AddSourceKeyOutcome::Consumed);
        assert_eq!(modal.focused_field(), AddSourceField::Host);
        assert_eq!(modal.handle_key(&key("enter")), AddSourceKeyOutcome::Submit);

        // Pressing Escape while a test is running returns its request_id for cancellation.
        drop(modal.begin_test(42).expect("valid config"));
        assert_eq!(
            modal.handle_key(&key("escape")),
            AddSourceKeyOutcome::Close {
                cancel_test_id: Some(42),
            }
        );
    }

    #[test]
    fn dropdown_toggle_switch_and_close_work_for_all_selects() {
        let mut modal = AddDataSourceModal::new_create();
        assert_eq!(modal.open_dropdown(), None);
        assert!(!modal.close_dropdown());

        // Opening PasswordStorage focuses its field and opens the dropdown.
        modal.toggle_dropdown(OpenSelectDropdown::PasswordStorage);
        assert_eq!(
            modal.open_dropdown(),
            Some(OpenSelectDropdown::PasswordStorage)
        );
        assert_eq!(modal.focused_field(), AddSourceField::PasswordStorage);

        // Switching directly to Environment replaces the open dropdown without closing first.
        modal.toggle_dropdown(OpenSelectDropdown::Environment);
        assert_eq!(modal.open_dropdown(), Some(OpenSelectDropdown::Environment));
        assert_eq!(modal.focused_field(), AddSourceField::Environment);

        // Clicking the same dropdown again toggles it closed.
        modal.toggle_dropdown(OpenSelectDropdown::Environment);
        assert_eq!(modal.open_dropdown(), None);

        // Opening SshAuthMethod on SSH / SSL tab and closing via close_dropdown().
        modal.set_tab(AddSourceTab::SshSsl);
        modal.ssh_enabled = true;
        modal.toggle_dropdown(OpenSelectDropdown::SshAuthMethod);
        assert_eq!(
            modal.open_dropdown(),
            Some(OpenSelectDropdown::SshAuthMethod)
        );
        assert_eq!(modal.focused_field(), AddSourceField::SshAuthMethod);
        assert!(modal.close_dropdown());
        assert_eq!(modal.open_dropdown(), None);
        assert!(!modal.close_dropdown());
    }

    #[test]
    fn escape_tab_engine_and_field_transitions_clear_open_dropdown() {
        let mut modal = AddDataSourceModal::new_create();

        // Enter on a focused dropdown opens it; Escape closes the dropdown without closing modal.
        modal.focus_field(AddSourceField::PasswordStorage);
        assert_eq!(
            modal.handle_key(&key("enter")),
            AddSourceKeyOutcome::Consumed
        );
        assert_eq!(
            modal.open_dropdown(),
            Some(OpenSelectDropdown::PasswordStorage)
        );
        assert_eq!(
            modal.handle_key(&key("escape")),
            AddSourceKeyOutcome::Consumed
        );
        assert_eq!(modal.open_dropdown(), None);
        assert_eq!(
            modal.handle_key(&key("escape")),
            AddSourceKeyOutcome::Close {
                cancel_test_id: None,
            }
        );

        // Tab closes an open dropdown and advances focus.
        modal.toggle_dropdown(OpenSelectDropdown::Environment);
        assert_eq!(modal.handle_key(&key("tab")), AddSourceKeyOutcome::Consumed);
        assert_eq!(modal.open_dropdown(), None);
        assert_eq!(modal.focused_field(), AddSourceField::ReadOnly);

        // Switching tabs clears open_dropdown.
        modal.toggle_dropdown(OpenSelectDropdown::PasswordStorage);
        modal.set_tab(AddSourceTab::SshSsl);
        assert_eq!(modal.open_dropdown(), None);

        // Switching engine clears open_dropdown.
        modal.toggle_dropdown(OpenSelectDropdown::SslMode);
        assert_eq!(modal.open_dropdown(), Some(OpenSelectDropdown::SslMode));
        modal.select_engine(DbEngine::MySql);
        assert_eq!(modal.open_dropdown(), None);

        // Focusing another field clears open_dropdown.
        modal.toggle_dropdown(OpenSelectDropdown::PasswordStorage);
        modal.focus_field(AddSourceField::Host);
        assert_eq!(modal.open_dropdown(), None);

        // Disabling SSH tunnel clears SshAuthMethod dropdown if it was open.
        modal.set_tab(AddSourceTab::SshSsl);
        modal.focus_field(AddSourceField::SshEnabled);
        assert_eq!(
            modal.handle_key(&key("space")),
            AddSourceKeyOutcome::Consumed
        );
        modal.toggle_dropdown(OpenSelectDropdown::SshAuthMethod);
        assert_eq!(
            modal.open_dropdown(),
            Some(OpenSelectDropdown::SshAuthMethod)
        );
        modal.ssh_enabled = false;
        modal.ensure_valid_focus();
        assert_eq!(modal.open_dropdown(), None);
    }

    #[test]
    fn dropdown_menu_builds_without_panic_across_all_selects_and_themes() {
        let light = KovaTheme::from_aether(
            std::sync::Arc::new(kova_theme::AetherTheme::builtin(
                kova_theme::BuiltinTheme::KovaLight,
            )),
            1,
        );
        for theme in [KovaTheme::islands_dark(), light] {
            let cp = ControlPalette::from_theme(&theme);
            let border_strong = hsla_from_rgba(theme.borders().strong);

            let env_rows: Vec<_> = EnvironmentTag::ALL
                .into_iter()
                .map(|tag| {
                    SelectInput::option_row(
                        SharedString::from(format!("test-env-{}", tag.display_name())),
                        tag.display_name(),
                        tag == EnvironmentTag::Prod,
                        &cp,
                    )
                })
                .collect();
            drop(render_select_dropdown_menu(
                120.0,
                env_rows,
                &cp,
                border_strong,
            ));

            let store_rows: Vec<_> = PasswordStorage::ALL
                .into_iter()
                .map(|policy| {
                    SelectInput::option_row(
                        SharedString::from(format!("test-store-{}", policy.display_name())),
                        policy.display_name(),
                        policy == PasswordStorage::Keychain,
                        &cp,
                    )
                })
                .collect();
            drop(render_select_dropdown_menu(
                210.0,
                store_rows,
                &cp,
                border_strong,
            ));

            let ssl_mode_rows: Vec<_> = SslMode::ALL
                .into_iter()
                .map(|mode| {
                    SelectInput::option_row(
                        SharedString::from(format!("test-ssl-{}", mode.display_name())),
                        mode.display_name(),
                        mode == SslMode::Require,
                        &cp,
                    )
                })
                .collect();
            drop(render_select_dropdown_menu(
                200.0,
                ssl_mode_rows,
                &cp,
                border_strong,
            ));

            let ssh_auth_rows: Vec<_> = SshAuthMethod::ALL
                .into_iter()
                .map(|method| {
                    SelectInput::option_row(
                        SharedString::from(format!("test-ssh-{}", method.display_name())),
                        method.display_name(),
                        method == SshAuthMethod::KeyPair,
                        &cp,
                    )
                })
                .collect();
            drop(render_select_dropdown_menu(
                230.0,
                ssh_auth_rows,
                &cp,
                border_strong,
            ));
        }
    }

    #[test]
    fn mongodb_and_redis_engines_set_default_ports_and_build_valid_configs() {
        let mut modal = AddDataSourceModal::new_create();
        modal.select_engine(DbEngine::MongoDb);
        assert_eq!(modal.engine(), DbEngine::MongoDb);
        assert_eq!(modal.port_text(), "27017");
        modal.environment = EnvironmentTag::Prod;
        let cfg = modal.build_draft_config(DataSourceId("mongo-prod".to_owned()));
        assert_eq!(cfg.engine, DbEngine::MongoDb);
        assert_eq!(cfg.port, Some(27_017));
        assert_eq!(cfg.environment, EnvironmentTag::Prod);

        modal.select_engine(DbEngine::Redis);
        assert_eq!(modal.engine(), DbEngine::Redis);
        assert_eq!(modal.port_text(), "6379");
        let redis_cfg = modal.build_draft_config(DataSourceId("redis-prod".to_owned()));
        assert_eq!(redis_cfg.engine, DbEngine::Redis);
        assert_eq!(redis_cfg.port, Some(6379));
    }
}
