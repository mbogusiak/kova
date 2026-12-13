//! Headless UI integration tests for KOVA-114 intent-first modals:
//! - Add Project (local directory + Git, stack detection, `main BASE`)
//! - New Task / Worktree / Agent (branch, symlink allowlist, env, port offset, collision & safety checks)
//! - `config.toml` modal (load, edit, syntax/semantic/secret validation, atomic save, reload, rollback)
//! - Existing `AddDataSourceModal` regression (`KOVA-066`/`KOVA-091` + `Cmd/Ctrl+V` paste).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration tests assert explicit invariants with panic-on-failure"
)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use gpui::{Keystroke, Modifiers};
use kova_config::{ConnectionScope, KovaPaths, SettingUpdate, SettingsDocument};
use kova_core::{BuildSystemKind, ProjectId};
use kova_ui::settings::{SettingsSource, SettingsView};
use kova_ui::{
    AddDataSourceModal, AddProjectField, AddProjectKeyOutcome, AddProjectModal,
    AddProjectSourceMode, AddSourceField, AddSourceKeyOutcome, ConfigModalErrorKind,
    ConfigTomlModal, DataSourceId, DbEngine, EnvironmentTag, NewTaskField, NewTaskKeyOutcome,
    NewTaskWorktreeModal, WorktreeHostCommand,
};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("kova-114-ui-{label}-{}-{seq}", std::process::id()));
        drop(fs::remove_dir_all(&path));
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

fn pid(temp: &TempDir, name: &str) -> ProjectId {
    let dir = temp.path().join("projects").join(name);
    fs::create_dir_all(&dir).unwrap();
    let paths = KovaPaths::from_roots(
        temp.path().join("config"),
        temp.path().join("data"),
        temp.path().join("cache"),
    )
    .unwrap();
    ProjectId::from_root(&dir, &paths).unwrap()
}

fn init_git_repo(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    let status = Command::new("git")
        .args(["init", "-b", "main"])
        .current_dir(dir)
        .status()
        .expect("git init");
    assert!(status.success());
    for args in [
        &["config", "user.name", "Kova Test"][..],
        &["config", "user.email", "test@kova.dev"][..],
    ] {
        let s = Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .expect("git config");
        assert!(s.success());
    }
    fs::write(dir.join("README.md"), "# test\n").unwrap();
    let add = Command::new("git")
        .args(["add", "."])
        .current_dir(dir)
        .status()
        .expect("git add");
    assert!(add.success());
    let commit = Command::new("git")
        .args(["commit", "-m", "init"])
        .current_dir(dir)
        .status()
        .expect("git commit");
    assert!(commit.success());
}

#[test]
fn add_project_modal_supports_local_directory_detects_stack_and_displays_main_base() {
    let temp = TempDir::new("add-local");

    // Gradle + Git repo
    let gradle_dir = temp.path().join("payments-gradle");
    init_git_repo(&gradle_dir);
    fs::write(gradle_dir.join("build.gradle.kts"), "plugins {}\n").unwrap();

    let mut modal = AddProjectModal::new();
    assert_eq!(modal.mode(), AddProjectSourceMode::LocalDirectory);
    modal.set_local_path(gradle_dir.to_string_lossy().into_owned());

    let preview = modal
        .preview()
        .expect("preview should populate for existing dir");
    assert_eq!(preview.display_name, "payments-gradle");
    assert_eq!(preview.stack, BuildSystemKind::Gradle);
    assert_eq!(preview.stack_label, "Gradle");
    assert_eq!(preview.main_base_branch, "main");
    assert_eq!(preview.main_base_badge, "main BASE");
    assert!(preview.is_git_repo);

    let submit = modal.try_submit().expect("valid local Gradle project");
    assert_eq!(submit.mode, AddProjectSourceMode::LocalDirectory);
    assert_eq!(submit.target_root, gradle_dir);
    assert!(submit.git_url.is_none());
    assert_eq!(submit.preview.main_base_badge, "main BASE");

    // Cargo without Git still displays `main BASE` fallback
    let cargo_dir = temp.path().join("cli-rust");
    fs::create_dir_all(&cargo_dir).unwrap();
    fs::write(cargo_dir.join("Cargo.toml"), "[package]\nname = \"cli\"\n").unwrap();
    modal.set_local_path(cargo_dir.to_string_lossy().into_owned());
    let cargo_preview = modal.preview().expect("cargo preview");
    assert_eq!(cargo_preview.stack, BuildSystemKind::Cargo);
    assert_eq!(cargo_preview.stack_label, "Cargo");
    assert_eq!(cargo_preview.main_base_badge, "main BASE");
    assert!(!cargo_preview.is_git_repo);

    // React frontend project (package.json with react)
    let react_dir = temp.path().join("ccp-front");
    fs::create_dir_all(&react_dir).unwrap();
    fs::write(
        react_dir.join("package.json"),
        r#"{"name":"ccp-front","dependencies":{"react":"^18.3.1"}}"#,
    )
    .unwrap();
    modal.set_local_path(react_dir.to_string_lossy().into_owned());
    let react_preview = modal.preview().expect("react preview");
    assert_eq!(react_preview.stack, BuildSystemKind::React);
    assert_eq!(react_preview.stack_label, "React");

    // Plain Node.js project (package.json without react)
    let node_dir = temp.path().join("node-service");
    fs::create_dir_all(&node_dir).unwrap();
    fs::write(
        node_dir.join("package.json"),
        r#"{"name":"node-service","dependencies":{"fastify":"^5.0.0"}}"#,
    )
    .unwrap();
    modal.set_local_path(node_dir.to_string_lossy().into_owned());
    let node_preview = modal.preview().expect("node preview");
    assert_eq!(node_preview.stack, BuildSystemKind::Node);
    assert_eq!(node_preview.stack_label, "Node.js");

    // Rejects traversal and missing directory
    modal.set_local_path("/tmp/kova/../escape");
    assert!(modal.try_submit().is_err());
    assert!(modal.error().is_some());

    modal.set_local_path(
        temp.path()
            .join("does-not-exist")
            .to_string_lossy()
            .into_owned(),
    );
    assert!(modal.try_submit().is_err());
    assert!(modal.error().is_some());
}

#[test]
fn add_project_modal_supports_git_url_and_rejects_embedded_credentials() {
    let temp = TempDir::new("add-git");
    let target = temp.path().join("cloned-repo");

    let mut modal = AddProjectModal::new();
    modal.set_mode(AddProjectSourceMode::GitRepository);
    assert_eq!(modal.active_field(), AddProjectField::GitUrl);

    // Reject plaintext credentials embedded in Git URL.
    modal.set_git_source(
        "https://alice:hunter2@github.com/acme/service.git",
        target.to_string_lossy().into_owned(),
    );
    let err = modal.try_submit().unwrap_err();
    assert!(
        err.to_ascii_lowercase().contains("credential"),
        "expected credential rejection, got: {err}"
    );

    // Accept clean HTTPS Git URL and show `main BASE` preview.
    modal.set_git_source(
        "https://github.com/acme/service.git",
        target.to_string_lossy().into_owned(),
    );
    let preview = modal.preview().expect("git preview");
    assert_eq!(preview.display_name, "service");
    assert_eq!(preview.main_base_badge, "main BASE");
    assert!(preview.is_git_repo);

    let outcome = modal.handle_key("enter", None, false);
    match outcome {
        AddProjectKeyOutcome::Submit(submit) => {
            assert_eq!(submit.mode, AddProjectSourceMode::GitRepository);
            assert_eq!(
                submit.git_url.as_deref(),
                Some("https://github.com/acme/service.git")
            );
            assert_eq!(submit.target_root, target);
            assert_eq!(submit.preview.main_base_badge, "main BASE");
        }
        other => panic!("expected Submit, got {other:?}"),
    }
}

#[test]
fn new_task_modal_configures_branch_symlinks_env_and_port_offset_and_rejects_unsafe_or_colliding_inputs()
 {
    let temp = TempDir::new("new-task");
    let project_id = pid(&temp, "proj-1");
    let mut modal = NewTaskWorktreeModal::new(project_id.clone(), Some("main".to_owned()))
        .with_existing_state(
            vec!["main".to_owned(), "feat/taken".to_owned()],
            vec![10, 20],
        );

    // Branch collision rejected.
    modal.branch = "feat/taken".to_owned();
    assert!(modal.try_submit().is_err());
    assert!(modal.error.as_deref().unwrap().contains("already exists"));

    // Unsafe symlink allowlist (traversal and relative) rejected.
    modal.branch = "feat/kova-114".to_owned();
    modal.symlink_allowlist_input = "/opt/shared/../secret".to_owned();
    assert!(modal.try_submit().is_err());
    modal.symlink_allowlist_input = "relative/path".to_owned();
    assert!(modal.try_submit().is_err());

    // Secret-bearing env var and URL credentials in env value rejected.
    modal.symlink_allowlist_input = "/opt/shared-sdk".to_owned();
    modal.env_overrides_input = "OPENAI_API_KEY=sk-plain".to_owned();
    assert!(modal.try_submit().is_err());
    modal.env_overrides_input = "SERVICE_URL=https://admin:pass@api.local".to_owned();
    assert!(modal.try_submit().is_err());

    // Colliding port offset rejected.
    modal.env_overrides_input = "SPRING_PROFILES_ACTIVE=dev, LOG_LEVEL=debug".to_owned();
    modal.port_offset_input = "20".to_owned();
    assert!(modal.try_submit().is_err());
    assert!(modal.error.as_deref().unwrap().contains("collides"));

    // Port overflow rejected.
    modal.port_offset_input = "100".to_owned();
    modal.base_port_input = "65500".to_owned();
    assert!(modal.try_submit().is_err());

    // Valid configuration succeeds.
    modal.port_offset_input = "35".to_owned();
    modal.base_port_input = "8080".to_owned();
    modal.active_field = NewTaskField::AgentProvider;
    assert_eq!(modal.handle_key("right", None), NewTaskKeyOutcome::Consumed);
    assert_eq!(modal.agent_provider.as_deref(), Some("claude"));

    let cmd = modal.try_submit().expect("valid new task config");
    assert_eq!(
        cmd,
        WorktreeHostCommand::CreateTaskWorktree {
            project_id,
            branch: "feat/kova-114".to_owned(),
            base: Some("main".to_owned()),
            agent_provider: Some("claude".to_owned()),
            symlink_allowlist: vec![PathBuf::from("/opt/shared-sdk")],
            env_overrides: BTreeMap::from([
                ("LOG_LEVEL".to_owned(), "debug".to_owned()),
                ("SPRING_PROFILES_ACTIVE".to_owned(), "dev".to_owned()),
            ]),
            port_offset: Some(35),
            base_port: Some(8080),
        }
    );
}

#[test]
fn config_toml_modal_loads_edits_validates_saves_atomically_reloads_and_rolls_back() {
    let temp = TempDir::new("config-modal");
    let config_path = temp.path().join("config.toml");

    // Seed initial config file with a comment to confirm lossless preservation.
    let initial = "# User custom header\n[editor]\ntab_size = 4\nfont_size = 13.0\n";
    fs::write(&config_path, initial).unwrap();

    // Also verify integration through SettingsView::open_config_toml_modal.
    let view = SettingsView::from_source(Some(&SettingsSource {
        settings_path: config_path.clone(),
        keymap_path: temp.path().join("keymap.toml"),
        contents: Some(initial.to_owned()),
        theme_ids: vec!["kova-islands-dark".to_owned()],
    }))
    .unwrap();
    let mut modal = view.open_config_toml_modal();
    assert_eq!(modal.applied_settings().editor.tab_size, 4);
    assert!(!modal.is_dirty());

    // 1. Valid edit + atomic save + reload applied config.
    modal
        .edit_field(SettingUpdate::EditorTabSize(2))
        .expect("valid tab size");
    assert!(modal.is_dirty());
    assert!(modal.inline_error().is_none());

    let saved = modal.save_and_reload().expect("atomic save and reload");
    assert_eq!(saved.applied.editor.tab_size, 2);
    assert_eq!(modal.applied_settings().editor.tab_size, 2);
    assert!(!modal.is_dirty());
    assert!(saved.reloaded_toml.contains("# User custom header"));

    // Verify file on disk matches reloaded config and no temp files remain.
    let on_disk = SettingsDocument::load_or_default(&config_path).unwrap();
    assert_eq!(on_disk.settings().editor.tab_size, 2);
    let entries: Vec<_> = fs::read_dir(temp.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec!["config.toml".to_owned()]);

    // 2. Invalid TOML syntax reports inline error and never mutates applied config or disk.
    modal.set_draft_toml("[editor\ntab_size = 2");
    assert_eq!(
        modal.inline_error().map(|e| e.kind),
        Some(ConfigModalErrorKind::Syntax)
    );
    assert!(modal.save_and_reload().is_err());
    assert_eq!(modal.applied_settings().editor.tab_size, 2);

    // 3. Invalid semantic bound reports inline error and never mutates applied config.
    modal.rollback_draft();
    assert!(!modal.is_dirty());
    assert!(modal.inline_error().is_none());
    let sem_err = modal
        .edit_field(SettingUpdate::EditorFontSize(999.0))
        .unwrap_err();
    assert_eq!(sem_err.kind, ConfigModalErrorKind::Semantic);
    assert_eq!(modal.applied_settings().editor.tab_size, 2);

    // 4. Plaintext secret in config.toml is rejected; Keychain/env references are allowed.
    modal.set_draft_toml("[editor]\ntab_size = 2\n[custom]\napi_key = \"sk-plaintext-leak\"\n");
    assert_eq!(
        modal.inline_error().map(|e| e.kind),
        Some(ConfigModalErrorKind::Semantic)
    );
    assert!(modal.save_and_reload().is_err());

    // Rollback restores last-known-good state cleanly.
    modal.rollback_draft();
    assert!(!modal.is_dirty());
    assert!(modal.inline_error().is_none());
    assert_eq!(modal.applied_settings().editor.tab_size, 2);

    // Keychain / env reference is accepted and saved.
    modal.set_draft_toml(
        "[editor]\ntab_size = 2\n[custom]\napi_key = \"keychain:kova/openai\"\ntoken = \"${GITHUB_TOKEN}\"\n",
    );
    assert!(modal.inline_error().is_none());
    let saved_refs = modal.save_and_reload().expect("secret references allowed");
    // Also verify direct file load via ConfigTomlModal::load_from_file.
    let direct_modal = ConfigTomlModal::load_from_file(&config_path).unwrap();
    assert_eq!(direct_modal.applied_settings().editor.tab_size, 2);
    assert!(saved_refs.reloaded_toml.contains("keychain:kova/openai"));
    assert!(saved_refs.reloaded_toml.contains("${GITHUB_TOKEN}"));
}

#[test]
fn add_data_source_modal_regression_preserves_controls_and_cmd_ctrl_v_paste() {
    let mut modal = AddDataSourceModal::new_create();

    // Engine selection works and updates defaults.
    modal.select_engine(DbEngine::PostgreSql);
    assert_eq!(modal.engine(), DbEngine::PostgreSql);
    assert_eq!(modal.port_text(), "5432");
    modal.select_engine(DbEngine::MySql);
    assert_eq!(modal.engine(), DbEngine::MySql);
    assert_eq!(modal.port_text(), "3306");

    // Scope, environment, and read-only controls remain reachable via UI/keyboard.
    modal.set_active_project_id(Some("proj-payments".to_owned()));
    modal.set_scope(ConnectionScope::Project {
        project_id: "proj-payments".to_owned(),
    });
    assert_eq!(
        modal.scope(),
        &ConnectionScope::Project {
            project_id: "proj-payments".to_owned()
        }
    );

    let key = |name: &str| Keystroke {
        modifiers: Modifiers::default(),
        key: name.to_owned(),
        key_char: None,
    };
    modal.focus_field(AddSourceField::Environment);
    assert_eq!(modal.focused_field(), AddSourceField::Environment);
    // Cycle Environment from None -> Dev -> Staging -> Prod (3 steps via `down`).
    for _ in 0..3 {
        assert_eq!(
            modal.handle_key(&key("down")),
            AddSourceKeyOutcome::Consumed
        );
    }

    modal.focus_field(AddSourceField::ReadOnly);
    assert_eq!(modal.focused_field(), AddSourceField::ReadOnly);
    assert_eq!(
        modal.handle_key(&key("space")),
        AddSourceKeyOutcome::Consumed
    );

    // Cmd+V (macOS platform) and Ctrl+V (Linux/Windows) both trigger PasteFromClipboard (KOVA-091).
    modal.focus_field(AddSourceField::Host);
    let cmd_v = Keystroke {
        modifiers: Modifiers {
            platform: true,
            ..Modifiers::default()
        },
        key: "v".to_owned(),
        key_char: None,
    };
    assert_eq!(
        modal.handle_key(&cmd_v),
        AddSourceKeyOutcome::PasteFromClipboard
    );
    let ctrl_v = Keystroke {
        modifiers: Modifiers {
            control: true,
            ..Modifiers::default()
        },
        key: "v".to_owned(),
        key_char: None,
    };
    assert_eq!(
        modal.handle_key(&ctrl_v),
        AddSourceKeyOutcome::PasteFromClipboard
    );

    // Pasting updates the focused field without corrupting other fields.
    modal.set_field_text(AddSourceField::Host, "");
    modal.paste_text("db.prod.internal");
    assert_eq!(modal.build_preview_url(), "mysql://db.prod.internal:3306");

    let (cfg, _secrets) = modal
        .build_config_and_secrets(|| DataSourceId("ds-kova-114".to_owned()))
        .expect("valid datasource config");
    assert_eq!(cfg.engine, DbEngine::MySql);
    assert_eq!(
        cfg.scope,
        ConnectionScope::Project {
            project_id: "proj-payments".to_owned()
        }
    );
    assert_eq!(cfg.environment, EnvironmentTag::Prod);
    assert!(cfg.read_only);

    // Test Connection remains reachable and produces a DatabaseCommand.
    let cmd = modal.begin_test(77).expect("test connection reachable");
    assert!(format!("{cmd:?}").contains("TestConnection"));
}
